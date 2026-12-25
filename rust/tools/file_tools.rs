//! Read, Edit and Write: the UTF-8 file tools.
use super::shell_tools::run_bounded;
use super::workspace::{
    MAX_EDIT_FILE_BYTES, TextEncoding as WorkspaceTextEncoding, Workspace, file_mtime_ms,
    path_lock, read_bounded_file,
};
use crate::fs_operations::{TextEncoding, find_similar_file, write_file_sync_and_flush};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// Legacy's `FileWriteTool.prompt()` output, verbatim
/// (`src/tools/FileWriteTool/prompt.ts:9-21`, on the wire as the tool
/// `description` per `src/utils/api.ts:169-176`).
///
/// Captured by running the legacy module — `bun .tmp-r50l8-capture.ts` with
/// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` and `NODE_ENV` unset and
/// `ANTHROPIC_MODEL` set — which wrote `.tmp-vim-probe/r50-l8/write.txt` and
/// reported **618 characters but 620 bytes**, sha256
/// `70103362310e68e4354843200e7d54db8cd08aefd058617ac9ddd98fc5b8eae0`. The
/// 2-byte difference is the single U+2014 EM DASH in "Prefer the Edit tool for
/// modifying existing files — it only sends the diff". This is the case
/// `chars()` cannot catch: replace that dash with `-` and the character count is
/// still 618, so the byte assertion in
/// [`write_description_is_the_legacy_prompt_verbatim`] is the load-bearing one.
///
/// Claim-vs-behaviour, checked in [`execute`] before porting:
///
/// * *"will overwrite the existing file if there is one"* — PASS,
///   [`write_editable_file`] replaces unconditionally.
/// * *"you MUST use the Read tool first … This tool will fail if you did not
///   read the file first"* — PASS: [`require_fresh_read`] bails "File has not
///   been read yet. Read it first before writing to it.", pinned by
///   [`transformed_instruction_partial_view_cannot_authorize_edit_or_write`].
/// * *"Prefer the Edit tool … it only sends the diff"* — advice; both tools send
///   whole-file content in this port and neither sends a diff, so the sentence
///   is a preference statement, not a contract. Noted, not "fixed": legacy's own
///   tools behave the same way here.
/// * *"NEVER create documentation files (*.md)…"* and *"Only use emojis…"* —
///   advice only, no executor surface.
pub const WRITE_DESCRIPTION: &str = r"Writes a file to the local filesystem.

Usage:
- This tool will overwrite the existing file if there is one at the provided path.
- If this is an existing file, you MUST use the Read tool first to read the file's contents. This tool will fail if you did not read the file first.
- Prefer the Edit tool for modifying existing files — it only sends the diff. Only use this tool to create new files or for complete rewrites.
- NEVER create documentation files (*.md) or README files unless explicitly requested by the User.
- Only use emojis if the user explicitly requests it. Avoid writing emojis to files unless asked.";

/// Legacy's `FileEditTool.prompt()` output, verbatim
/// (`getDefaultEditDescription` in `src/tools/FileEditTool/prompt.ts:9-31`, on the
/// wire per `src/utils/api.ts:169-176`).
///
/// Measured, not transcribed: `.tmp-vim-probe/r50-l8/edit.txt`, **1095 chars =
/// 1095 bytes** (pure ASCII), sha256
/// `50a851ce06c2e219aa83c30ead8f0a70693dcc9bfec417d0355aa7fe948a3833`, no
/// trailing newline.
///
/// ## This text is dynamic in legacy, and the port is the EXTERNAL-BUILD branch
///
/// Two inputs, both measured rather than assumed:
///
/// * `process.env.USER_TYPE === 'ant'` appends a further bullet ("Use the
///   smallest `old_string` that's clearly unique— ). The capture ran with
///   `USER_TYPE` unset, which is this repository's own stated external-build
///   condition, so 1095 bytes is the non-ant text. An ant build would be longer.
/// * `isCompactLinePrefixEnabled()` chooses how the line-number prefix is
///   *named* in the second bullet: `"line number + tab"` when compact is on,
///   `"spaces + line number + arrow"` when off. Measured
///   `isCompactLinePrefixEnabled() === true` (`bun .tmp-r50l8-capture.ts`),
///   because the `GrowthBook` killswitch `tengu_compact_line_prefix_killswitch`
///   defaults false (`src/utils/file.ts:278-285`) — so "line number + tab" is
///   the live wording, and it is the wording that matches this port's Read output
///   after [`apply_read_line_numbers`].
///
/// Claim-vs-behaviour (re-derived against `FileEditTool.ts` by lane r80; the
/// earlier note here described the pre-r80 executor, which quoted straight
/// matches only and substituted the first of several):
///
/// * *"exact string replacements"* — PASS. [`apply_edit_to_file`] is legacy's
///   `applyEditToFile` (`utils.ts:206-228`), including the empty-replacement
///   branch that also removes the line's own newline.
/// * *"use your Read tool at least once … will error if you attempt an edit
///   without reading the file"* — PASS, and this is the sentence that documents
///   the `has_snapshot` / `is_partial_view` guard; pinned by
///   [`transformed_instruction_partial_view_cannot_authorize_edit_or_write`].
/// * *"preserve the exact indentation … Never include any part of the line
///   number prefix in the `old_string`"* — depends on Read actually emitting a
///   prefix. It did not (see [`READ_DESCRIPTION`]); that is the behaviour fix
///   this port came with.
/// * *"The edit will FAIL if `old_string` is not unique"* — PASS: without
///   `replace_all`, `matches > 1` bails with legacy's sentence
///   (`FileEditTool.ts:329-343`), pinned by
///   [`edit_requires_a_unique_match_without_replace_all`] and end-to-end by
///   `tests/tools_lane_r80.rs`.
/// * *"Use `replace_all` for replacing … every instance"* — PASS,
///   `apply_edit_to_file(.., replace_all = true)`.
/// * *implicitly: the file's own typography and encoding survive* — PASS:
///   [`find_actual_string`]/[`preserve_quote_style`] bridge curly quotes and
///   [`read_editable_file`]/[`write_editable_file`] round-trip UTF-8, UTF-16LE
///   and UTF-16BE, plus the original CRLF/LF choice. A `new_string` containing
///   LF is re-expanded to CRLF for a CRLF file, which is `writeTextContent`'s
///   job (`utils/file.ts:91-95`).
/// (line 4 above) — the space before that line's newline is real and load
/// bearing. It comes from the template in `getPreReadInstruction`
/// (`FileEditTool/prompt.ts:5`, which ends `… without reading the file. ` with a
/// trailing space) and is the single byte that separates 1095 from 1094, so it is
/// written as an explicit `" \n"` fragment inside the `concat!` below rather than
/// as trailing whitespace a formatter or editor could strip without anyone
/// noticing.
pub const EDIT_DESCRIPTION: &str = concat!(
    r#"Performs exact string replacements in files.

Usage:
- You must use your `Read` tool at least once in the conversation before editing. This tool will error if you attempt an edit without reading the file."#,
    " \n",
    r#"- When editing text from Read tool output, ensure you preserve the exact indentation (tabs/spaces) as it appears AFTER the line number prefix. The line number prefix format is: line number + tab. Everything after that is the actual file content to match. Never include any part of the line number prefix in the `old_string` or new_string.
- ALWAYS prefer editing existing files in the codebase. NEVER write new files unless explicitly required.
- Only use emojis if the user explicitly requests it. Avoid adding emojis to files unless asked.
- The edit will FAIL if `old_string` is not unique in the file. Either provide a larger string with more surrounding context to make it unique or use `replace_all` to change every instance of `old_string`.
- Use `replace_all` for replacing and renaming strings across the file. This parameter is useful if you want to rename a variable for instance."#,
);

/// Legacy's `FileReadTool.prompt()` output, verbatim
/// (`renderPromptTemplate` at `src/tools/FileReadTool/prompt.ts:27-58`, called by
/// `FileReadTool.ts:347-359`, on the wire per `src/utils/api.ts:169-176`).
///
/// Measured: `.tmp-vim-probe/r50-l8/read.txt`, **1680 chars = 1680 bytes**,
/// sha256 `5c903c060a6d4f7f191ba7a5fc8553b28fcae15c302e7d143a073332821640fd`,
/// 14 lines, no trailing newline.
///
/// ## Three of legacy's interpolations resolve to NOTHING, and that is measured
///
/// `prompt()` computes the text from `getDefaultFileReadingLimits()`, whose two
/// prompt-shaping fields come from the `GrowthBook` override `tengu_amber_wren` and
/// are `undefined` by default (`src/tools/FileReadTool/limits.ts:76-85`). So in
/// the default configuration:
///
/// * `includeMaxSizeInPrompt` is not `true` → the `. Files larger than
///   <size> will return an error…` clause on the "reads up to" line is ABSENT.
///   The captured line 5 ends at "beginning of the file" — which is why this port
///   leaves `FILE_LIMIT_BYTES` (1 MiB) alone even though legacy's own
///   `MAX_OUTPUT_SIZE` is 262144: neither number appears on the wire, so
///   "fixing" the cap here would chase a difference nobody advertises.
/// * `targetedRangeNudge` is not `true` → `OFFSET_INSTRUCTION_DEFAULT` wins, i.e.
///   "it's recommended to read the whole file by not providing these parameters",
///   not the TARGETED wording.
/// * `isPDFSupported()` is `true` (measured with `ANTHROPIC_MODEL=qwork-auto`;
///   the gate is `!model.toLowerCase().includes('claude-3-haiku')`) → the PDF
///   bullet IS present. On a claude-3-haiku main-loop model legacy omits it, so
///   this literal is the non-3-haiku branch.
///
/// ## Claim-vs-behaviour: line 8 forced an executor change (the Glob precedent)
///
/// * **"Results are returned using cat -n format, with line numbers starting at
///   1"** — **FAILED before this lane.** `read_lines` returned the raw slice with
///   no prefix whatsoever, and the pre-existing test asserted `"first\nsecond\n"`
///   verbatim. This is not a prose quibble: legacy really does number, measured by
///   calling `mapToolResultToToolResultBlockParam` on a live `call()` result
///   (`.tmp-r50l8-readsem.ts` → `.tmp-vim-probe/r50-l8/_read-semantics.json`):
///   `"one\ntwo\nthree\n"` reaches the model as
///   `"1\tone\n2\ttwo\n3\tthree\n4\t"`. The same sentence is *load-bearing for
///   Edit*: [`EDIT_DESCRIPTION`] tells the model the prefix is "line number + tab"
///   and to strip it from `old_string`, which is actively misleading while Read
///   emits no prefix. Fixed by [`apply_read_line_numbers`].
/// * **"By default, it reads up to 2000 lines"** — **FALSE IN LEGACY ITSELF**,
///   measured, so deliberately NOT "fixed" here. `MAX_LINES_TO_READ` (2000) is
///   only ever a *caller* argument (`src/utils/attachments.ts:3151`); Read's
///   `limit` defaults to `undefined`, and `readFileInRange(path, lineOffset,
///   limit /* undefined → endLine = Infinity */, …)` then returns everything.
///   The probe read a 3000-line file with no `limit` and got **3001 lines back**
///   (`_read-probe.json` → `default.returnedLines`). Rust's
///   `limit.unwrap_or(usize::MAX)` reproduces legacy's behaviour exactly. Adding a
///   2000-line default to match the *sentence* would be adding a bug.
/// * *"must be an absolute path, not a relative path"* — Rust resolves a relative
///   `file_path` against `workspace.root` instead of rejecting it (see
///   `Workspace::resolve_file`); legacy's `expandPath` also does not reject a
///   relative path, so the sentence over-promises in both. PASS by parity.
/// * *"can only read files, not directories"* — PASS, `read_utf8` bails
///   "Read requires a file of at most 1 MiB" for `!metadata.is_file()`.
/// * *"okay to read a file that does not exist; an error will be returned"* —
///   PASS (`path.metadata()` errors).
/// * *"can read images … PDF … Jupyter notebooks"* — **images: IMPLEMENTED by
///   the arm at [`execute_with_cancel`]'s `IMAGE_EXTENSIONS` check**; PDF with
///   `pages` IS implemented ([`extract_pdf_pages`]) and so is the whole-document
///   read ([`read_pdf_document`], one `document` block via `content_blocks`);
///   `.ipynb` is served by the notebook arm below, which delegates the cell
///   processing and the mapped block array to `rust/tools/notebook.rs`
///   (`read_for_tool` / `cells_json` / `cells_to_blocks`). An image's pixels travel in
///   `ToolResult::content_blocks` as legacy's `[{type:'image', source:{…}}]`
///   array (`FileReadTool.ts:654-668`), and its coordinate note travels as the
///   separate `isMeta` user message of [`image_meta_note`] (`:879-890`).
///
///   One more correction, because this bullet used to be the evidence for the
///   claim that the binary "advertises images and does not deliver them". The
///   claim was wrong about the advertising: **[`READ_DESCRIPTION`] has no
///   production consumer at all.** `grep -rn READ_DESCRIPTION rust/` yields only
///   this constant, doc references to it, and the tests below that keep it equal
///   to the captured legacy bytes. The string the request builder actually sends
///   is the literal at `rust/tools/mod.rs:794`, "Read a UTF-8 file under the
///   workspace" (forwarded by `providers.rs:220`), measured off a real request
///   body by `tests/read_image_fixture.rs`. Legacy's advertised description is
///   `FileReadTool.prompt()` -> `renderPromptTemplate`
///   (`src/tools/FileReadTool/prompt.ts:27-49`), which DOES contain the image
///   bullet, so Rust's short literal diverges from legacy in the
///   UNDER-claiming direction. That divergence is not this lane's to fix — it
///   lives in `tools/mod.rs`, owned by no lane — but it does mean the
///   protocol-level mismatch is a schema-literal gap, not a promise the model
///   was tricked with.
/// * *"If you read a file that exists but has empty contents you will receive a
///   system reminder warning in place of file contents"* — **CLOSED by this
///   lane.** Legacy's mapper (`FileReadTool.ts:700-711`) substitutes one of two
///   `<system-reminder>` stubs when `data.file.content` is falsy; the port used
///   to return `""` from [`render_read_output`] and emit no reminder at all.
///   Both branches now live in [`empty_read_warning`], keyed on the same
///   `startLine`/`totalLines` the numbering uses. Rewritten from the earlier
///   draft of this bullet, which pinned only the shorter-than-offset text and
///   consequently implied the `totalLines === 0` branch was the empty-file one.
///   It is not: measured `empty_noOffset` under bun
///   (`.tmp-r70/probe4.ts`, driving the real `call()` then
///   `mapToolResultToToolResultBlockParam`), a zero-byte file reports
///   `totalLines: 1`, so the empty file gets
///   `<system-reminder>Warning: the file exists but is shorter than the provided
///   offset (1). The file has 1 lines.</system-reminder>` and the
///   "contents are empty" wording is unreachable from a real read.
pub const READ_DESCRIPTION: &str = r#"Reads a file from the local filesystem. You can access any file directly by using this tool.
Assume this tool is able to read all files on the machine. If the User provides a path to a file assume that path is valid. It is okay to read a file that does not exist; an error will be returned.

Usage:
- The file_path parameter must be an absolute path, not a relative path
- By default, it reads up to 2000 lines starting from the beginning of the file
- You can optionally specify a line offset and limit (especially handy for long files), but it's recommended to read the whole file by not providing these parameters
- Results are returned using cat -n format, with line numbers starting at 1
- This tool allows Claude Code to read images (eg PNG, JPG, etc). When reading an image file the contents are presented visually as Claude Code is a multimodal LLM.
- This tool can read PDF files (.pdf). For large PDFs (more than 10 pages), you MUST provide the pages parameter to read specific page ranges (e.g., pages: "1-5"). Reading a large PDF without the pages parameter will fail. Maximum 20 pages per request.
- This tool can read Jupyter notebooks (.ipynb files) and returns all cells with their outputs, combining code, text, and visualizations.
- This tool can only read files, not directories. To read a directory, use an ls command via the Bash tool.
- You will regularly be asked to read screenshots. If the user provides a path to a screenshot, ALWAYS use this tool to view the file at the path. This tool will work with all temporary file paths.
- If you read a file that exists but has empty contents you will receive a system reminder warning in place of file contents."#;

pub(crate) const FILE_LIMIT_BYTES: u64 = 1024 * 1024;

/// `IMAGE_EXTENSIONS` (`src/tools/FileReadTool/FileReadTool.ts:188`) — the
/// extensions `Read` routes to the image producer. Note `jpg` AND `jpeg`, and
/// that `svg` is NOT here even though `validateInput`'s binary-extension gate
/// excludes it separately (`:471-482`, which excludes PDF/images/SVG because
/// "this tool renders them natively").
pub(crate) const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// `FILE_UNCHANGED_STUB` (`src/tools/FileReadTool/prompt.ts:7-8`) — the whole
/// `tool_result` for a deduped Read (`FileReadTool.ts:686-690`).
///
/// Measured, not retyped: `.loop/r90-laneA/pdf-text-probe.ts` ran the real
/// `mapToolResultToToolResultBlockParam` on a `file_unchanged` result and
/// reported 156 bytes / 154 characters with exactly one non-ASCII code point,
/// `U+2014 EM DASH` at index 116 — the dash before "refer to that instead".
/// The byte and code-point counts are asserted by
/// [`file_unchanged_stub_matches_the_legacy_bytes`], because character count
/// alone cannot see a dash swapped for a hyphen.
pub(crate) const FILE_UNCHANGED_STUB: &str = "File unchanged since last read. The content from the earlier Read tool_result in this conversation is still current — refer to that instead of re-reading.";

/// `CYBER_RISK_MITIGATION_REMINDER` (`src/tools/FileReadTool/FileReadTool.ts:729-731`),
/// verbatim — 340 UTF-8 bytes.
///
/// Legacy's mapper appends it to every `text` `tool_result` whose selected
/// content is truthy (`FileReadTool.ts:698-702`), i.e. NOT to the
/// `file_unchanged` stub and NOT to either `<system-reminder>` empty/offset
/// warning. Measured with the real mapper under bun
/// (`E:/tmp-a6/l5b-mapper-probe.ts`): 17-byte base result, 357 bytes on a
/// non-exempt model (340-byte delta), and the live wire differential
/// (`E:/tmp-a6/l5b-legacy-sonnet-wire.jsonl`) is 4751 vs Rust's 4411.
pub(crate) const CYBER_RISK_MITIGATION_REMINDER: &str = "\n\n<system-reminder>\nWhenever you read a file, you should consider whether it would be considered malware. You CAN and SHOULD provide analysis of malware, what it is doing. But you MUST refuse to improve or augment the code. You can still analyze existing code, write reports, or answer questions about the code behavior.\n</system-reminder>\n";

/// Legacy `shouldIncludeFileReadMitigation()` (`FileReadTool.ts:733-739`) over
/// an explicit model string: `!MITIGATION_EXEMPT_MODELS.has(getCanonicalName(model))`.
///
/// `firstPartyNameToCanonical` (`src/utils/model/model.ts:277-343`) answers
/// `claude-opus-4-6` for any 1P-format name *containing* that fragment (date
/// suffixes, Bedrock/Vertex ARNs), and its own name otherwise. Before that,
/// `parseUserSpecifiedModel` resolves the family aliases: only `opus` and
/// `best` reach the Opus default, and `getDefaultOpusModel()` honours
/// `ANTHROPIC_DEFAULT_OPUS_MODEL` (`model.ts:121-133`). `opusplan` resolves to
/// the balance/Sonnet model, so it is NOT exempt.
///
/// Measured against the real mapper under bun:
/// `claude-opus-4-6` and `us.anthropic.claude-opus-4-6-v1` → no reminder;
/// `opus` (with `ANTHROPIC_DEFAULT_OPUS_MODEL` unset) → no reminder;
/// `claude-sonnet-4-6` and `my-opus-4-6-clone` → reminder.
///
/// `None` is legacy's default main-loop model for a PAYG/Pro/Enterprise
/// account (`getDefaultMainLoopModelSetting`, `model.ts:195-217`), which is a
/// Sonnet — not exempt. A Max/Team-Premium default of Opus is not
/// distinguishable here because no model string reaches this layer for it;
/// every session that pins a model (flag, env, settings `model`) is exact.
pub(crate) fn file_read_mitigation_included(model: Option<&str>) -> bool {
    let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    let lowered = model.to_ascii_lowercase();
    // `parseModelContextSuffix` strips the trailing `[1m]` before the alias
    // switch (`model.ts:529-533`).
    let base = lowered.split('[').next().unwrap_or_default();
    let resolved = match base {
        "opus" | "best" => std::env::var("ANTHROPIC_DEFAULT_OPUS_MODEL")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "claude-opus-4-6".to_owned()),
        other => other.to_owned(),
    };
    // Catalog-first: the `file_read_mitigation` bit is false only for the
    // Opus 4.6 family. The lookup uses the first-party scope because the
    // exemption is model-name based, not provider based. An unknown id keeps
    // `firstPartyNameToCanonical`'s substring rule.
    crate::model_catalog::capability_or_else(
        &resolved,
        crate::api::ProviderKind::Anthropic,
        crate::model_catalog::ModelCapability::FileReadMitigation,
        || legacy_file_read_mitigation_included(&resolved),
    )
}

/// Pre-catalog exemption rule: `!resolved.contains("claude-opus-4-6")`.
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_file_read_mitigation_included(resolved: &str) -> bool {
    !resolved.contains("claude-opus-4-6")
}

/// The session model the reminder gate consults.
///
/// The production assembly stamps `tools::set_session_model(options.model)` at
/// registry open (`main.rs`), which is the raw user-specified setting — the
/// same input legacy feeds `parseUserSpecifiedModel`. When no setting was
/// given, fall back to the two env names the CLI's own model chain reads, in
/// the order [`read_pdf_document_model`] uses.
pub(crate) fn mitigation_model() -> Option<String> {
    super::bash_prompt::session_model().or_else(|| {
        ["CODENESS_MODEL", "ANTHROPIC_MODEL"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .map(|value| value.trim().to_owned())
            .find(|value| !value.is_empty())
    })
}

/// Append the reminder to a text-arm Read result, exactly where legacy's
/// mapper does. `output` is the numbered result; the two empty/offset warnings
/// are NOT text-arm content and must keep their legacy bytes.
///
/// `model` is passed in so the rule is a pure function of its inputs and the
/// bytes can be pinned without touching the process-global session model.
fn append_file_read_mitigation(output: &mut String, model: Option<&str>) {
    if output.starts_with("<system-reminder>Warning: the file exists but") {
        return;
    }
    if file_read_mitigation_included(model) {
        output.push_str(CYBER_RISK_MITIGATION_REMINDER);
    }
}

/// `DEFAULT_MAX_OUTPUT_TOKENS` (`src/tools/FileReadTool/limits.ts:18`).
///
/// This is the `maxTokens` the image path budgets against
/// (`FileReadTool.ts:869` passes `fileReadingLimits?.maxTokens ?? defaults.maxTokens`
/// into `readImageWithTokenBudget`), and — unlike `maxSizeBytes`, which images
/// explicitly do NOT honour (`:867-868` "Images have their own size limits
/// (token budget + compression) — don't apply the text maxSizeBytes cap") — it
/// is the only cap that gates an image read.
pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 25000;

/// `getEnvMaxTokens` + the default tier (`limits.ts:24-33`, `:67-74`).
///
/// `CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS` parsed with `parseInt(x, 10)` and
/// kept only when `> 0`; unset/garbage/0/negative fall through to
/// [`DEFAULT_MAX_OUTPUT_TOKENS`]. Split out from [`image_read_max_tokens`] so
/// the truth table is testable without mutating the process environment.
///
/// The third legacy tier — the `tengu_amber_wren` GrowthBook override — is not
/// ported anywhere in this tree (see `attachments.rs`'s [`super::super`]
/// `ReadLimits`, which documents the same omission), so env-then-default is
/// the whole precedence chain here.
pub(crate) fn image_read_max_tokens_from_env(env: Option<&str>) -> u64 {
    let parsed = env
        .and_then(|raw| raw.trim().split(|c: char| !c.is_ascii_digit()).next())
        .filter(|digits| !digits.is_empty())
        .and_then(|digits| digits.parse::<u64>().ok())
        .filter(|value| *value > 0);
    parsed.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
}

/// The live `maxTokens` for this process's image reads.
fn image_read_max_tokens() -> u64 {
    image_read_max_tokens_from_env(
        std::env::var("CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS")
            .ok()
            .as_deref(),
    )
}

/// Legacy `validateContentTokens` (`FileReadTool.ts:755-772`) without the API
/// count: the text arm's `maxTokens` gate.
///
/// `countTokensWithAPI` is a network call this port never makes, so — exactly
/// as `attachments.rs::read_for_attachment` already does for the `@`-mention
/// path — the rough estimate is used directly. Legacy itself falls back to
/// the estimate when the API call fails (`FileReadTool.ts:767`,
/// `tokenCount ?? tokenEstimate`), and the tiny-file fast path
/// (`tokenEstimate <= effectiveMaxTokens / 4` → return) is preserved: it only
/// avoids the network call, never changes the verdict, so it is subsumed by
/// the single `> effectiveMaxTokens` check below.
///
/// The estimate is `roughTokenCountEstimationForFileType(content, ext)`
/// (`tokenEstimation.ts:234-242` over `:203-208`): `Math.round(len / 4)` — or
/// `/ 2` for json/jsonl/jsonc — where `len` is UTF-16 length, which
/// `attachments::js_len` reproduces. `effectiveMaxTokens` is the same env-var
/// precedence the image arm uses ([`image_read_max_tokens`]), i.e.
/// `getDefaultFileReadingLimits().maxTokens` (`limits.ts:67-74`) minus the
/// unported `GrowthBook` tier.
///
/// The served content is the *selected* slice, not the whole file: legacy
/// validates `content` after `readFileInRange` (`FileReadTool.ts:1030`), so
/// `read_lines(...)`'s output — the joined slice — is the argument, not the
/// pre-slice bytes. An explicit `limit` therefore shrinks the estimate, which
/// is why a large file read with a small `limit` does not throw.
fn validate_content_tokens(content: &str, ext: &str) -> Result<()> {
    let effective_max_tokens = image_read_max_tokens();
    let token_estimate = crate::attachments::rough_token_count_for_file_type(content, ext);
    if token_estimate > effective_max_tokens {
        bail!(
            "File content ({} tokens) exceeds maximum allowed tokens ({}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file.",
            token_estimate,
            effective_max_tokens
        );
    }
    Ok(())
}

/// This port's own disclosure line for an image `Read`, kept in
/// [`crate::tools::ToolResult::content`] — it is NOT legacy's text.
///
/// It is NOT on the wire: with [`crate::tools::ToolResult::content_blocks`] set,
/// the wire `content` for this arm is legacy's array of one image block
/// (`FileReadTool.ts:656-668`) and this string is what the transcript, the TUI and
/// `--output-format json` show. Its predecessor — "The image block itself is NOT
/// on the wire: this tool's result field is text, so no pixels were sent to the
/// model." — was written while that was true, and once the array shape landed it
/// would tell a reader looking at a delivered image that nothing had been
/// delivered. So the line now states what travelled, which is what the reader needs.
///
/// The coordinate note is deliberately NOT part of it: legacy delivers that as a
/// separate `isMeta` user message ([`image_meta_note`]), and a copy here would
/// reach the model twice.
///
/// Deliberately free of the word "base64": the wire fixture asserts the text half
/// of an image result never smuggles the payload, and a note containing the term
/// would make that check mean less than it says.
pub(crate) const IMAGE_BLOCK_SENT_NOTE: &str =
    "Image read: the pixels were sent to the model as an image block.";

/// Legacy's `[Image: …]` coordinate note for one read — the TEXT of the
/// separate `isMeta` user message, not part of the tool result.
///
/// `FileReadTool.ts:879-890` returns
/// `newMessages: [createUserMessage({ content: createImageMetadataText(dimensions), isMeta: true })]`
/// from the image arm, and the loop appends that message AFTER the tool result
/// (`toolExecution.ts:1566-1570`). So this value leaves the tool beside the
/// result, through the same side channel `SkillTool`'s `newMessages` uses, and
/// never inside the result text.
///
/// `None` is legacy's own `null`: the ternary at `:879` yields it when the
/// result carries no dimensions, and `create_image_metadata_text` yields it for
/// dimensions too sparse to describe when no source path is given. Legacy passes
/// that `null` straight through and then spreads `...(metadataText && {newMessages})`,
/// so an `None` here means NO message at all — not an empty one.
pub(crate) fn image_meta_note(file: &crate::image_resizer::ImageReadFile) -> Option<String> {
    // `data.file.dimensions ? createImageMetadataText(data.file.dimensions) : null`
    file.dimensions
        .as_ref()
        .and_then(|dimensions| crate::image_resizer::create_image_metadata_text(dimensions, None))
        .map(std::borrow::Cow::into_owned)
}

/// The `Read` tool's whole image path: produce, then hand back both halves.
///
/// Returns `(text, wire_blocks, meta_note)`:
///
/// * `wire_blocks` is legacy's `case 'image'` content array
///   (`FileReadTool.ts:656-668`) — one `{type:'image', source:{type:'base64',
///   data, media_type}}` block and NOTHING else.
/// * `meta_note` is [`image_meta_note`]: the TEXT of the separate `isMeta` user
///   message legacy returns as `newMessages` (`:879-890`). It is NOT part of the
///   result text, which is why it is a third return value rather than a line
///   appended to `text`.
///
/// Both travel out of the tool beside the `String` result, through the same
/// per-executor side channel the `Skill` tool's `newMessages` uses: `blocks_out`
/// becomes `ToolResult::content_blocks`, and the note becomes a
/// [`crate::api::RichMessage::meta_user`] turn the loop pushes AFTER the
/// tool-results message.
///
/// This is the single place the image producer is called from the real tool
/// dispatcher (`execute_capturing_blocks`'s `IMAGE_EXTENSIONS` arm), and therefore
/// the reachability proof for [`crate::image_resizer`]'s producer — until this
/// call existed, `NativeImageCodec` had no read-tool consumer at all.
///
/// ## Why a text half exists at all
///
/// Legacy's image `tool_result` has no text in it, so [`IMAGE_BLOCK_SENT_NOTE`] is
/// NOT wire content for this arm — it is the summary kept in `ToolResult::content`
/// for the readers that cannot render blocks (transcript, TUI,
/// `--output-format json`), and it stays the return value of the string-only
/// [`execute`] wrapper so every existing text-level test of the producer policy
/// still runs. The coordinate note is deliberately NOT in that summary: legacy
/// delivers it as its own message, and a copy in both places would reach the
/// model twice.
///
/// What the producer contributes to the block — magic-byte format detection, the
/// resize ladder, the token budget, the compression escalation, and the text
/// `IMAGE_EXTENSIONS` dispatch that feeds them — is unchanged by the array shape,
/// and every legacy-observable *error* string stays exactly as it was, because
/// legacy throws and the model gets an error:
///
/// * empty file → `Image file is empty: <path>` (`FileReadTool.ts:1110`). The
///   path is the RESOLVED path, because legacy's `filePath` argument at `:869`
///   is `resolvedFilePath`, not the model's `file_path`.
/// * oversized and incompressible → `Unable to resize image — dimensions
///   exceed the 2000x2000px limit …`, or `Unable to resize image (… raw, …
///   base64). The image exceeds the 5MB API limit …`, both from
///   `imageResizer.ts:422-431`, carried by `ImageResizeError`.
///
/// An error is a STRING result with `is_error: true` (`toolExecution.ts:402`), so
/// `read_image_result` returns `Err` and neither a block array nor a note. That is
/// pinned by `a_failed_image_read_sends_legacys_error_text_with_the_error_flag` in
/// `tests/read_image_wire_fixture.rs`.
///
/// The `<path>` is run through [`crate::commit_attribution::strip_verbatim`]
/// before it reaches the message. `Workspace::resolve_file` canonicalizes, which
/// on Windows yields the `\\?\` form, while legacy's `expandPath` never produces
/// one — so without the strip this model-facing string would read
/// `Image file is empty: \\?\C:\Users\…`, a spelling of the path that legacy
/// cannot emit. `drain_instruction_read_targets` already does the same
/// conversion for the same reason.
///
/// Deliberately NOT done: base64-ing the image into the TEXT field as a
/// workaround, which is what `[Image: …]`+note used to be. Pixels now travel in
/// the block where the API renders them, not in a string the model reads as
/// ~1.33 tokens per source byte while seeing nothing.
///
/// Two more consequences, unchanged and deliberate: the image arm records no
/// `readFileState` snapshot, matching legacy (`:1032` text / `:842` notebook only),
/// and it does NOT call `enqueue_instruction_read_target` even though legacy adds
/// images to `nestedMemoryAttachmentTriggers` (`:870`) — that queue feeds the
/// instruction subsystem and an image has no instruction content, so the decision
/// is above this lane. `an_image_read_records_no_text_snapshot` pins the behaviour
/// so any change to it is visible.
fn read_image_result(path: &std::path::Path) -> Result<(String, Vec<Value>, Option<String>)> {
    let display_path = crate::commit_attribution::strip_verbatim(&path.display().to_string());
    let source =
        fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
    Workspace::ensure_single_link_read(&source)
        .with_context(|| format!("could not read {}", path.display()))?;
    let file = crate::image_resizer::read_open_image_with_token_budget(
        source,
        path,
        &display_path,
        image_read_max_tokens() as usize,
    )
    .map_err(|error| anyhow::anyhow!("{}", error.0))?;
    // `FileReadTool.ts:656-668` — the exact three-key source object, built in
    // legacy's insertion order (`type`, `data`, `media_type`). Key ORDER is not
    // reproducible by this build (no `serde_json` `preserve_order`, so maps
    // serialise sorted); the wire fixture compares `Value`s for that reason.
    let block = serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "data": file.base64,
            "media_type": file.media_type,
        },
    });
    Ok((
        IMAGE_BLOCK_SENT_NOTE.to_owned(),
        vec![block],
        image_meta_note(&file),
    ))
}

/// `PDF_MAX_PAGES_PER_READ` (`src/constants/apiLimits.ts:77`).
pub(crate) const PDF_MAX_PAGES_PER_READ: u64 = 20;
/// `PDF_MAX_EXTRACT_SIZE` (`src/constants/apiLimits.ts:72`).
pub(crate) const PDF_MAX_EXTRACT_SIZE: u64 = 100 * 1024 * 1024;
/// `PDF_EXTRACT_SIZE_THRESHOLD` (`src/constants/apiLimits.ts:66`): above this
/// size a whole-document read renders the pages as a side effect
/// (`FileReadTool.ts:959-977`).
pub(crate) const PDF_EXTRACT_SIZE_THRESHOLD: u64 = 3 * 1024 * 1024;
/// `PDF_AT_MENTION_INLINE_THRESHOLD` (`src/constants/apiLimits.ts:83`): the
/// page count above which a whole-document read is refused
/// (`FileReadTool.ts:948-955`).
pub(crate) const PDF_AT_MENTION_INLINE_THRESHOLD: u64 = 10;
/// `getPDFPageCount`'s `execFileNoThrow` timeout (`src/utils/pdf.ts:122-125`).
const PDFINFO_TIMEOUT: Duration = Duration::from_secs(10);
/// `extractPDFPages`' `execFileNoThrow` timeout (`src/utils/pdf.ts:231-234`).
const PDF_EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);

static PDF_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Legacy's parsed page range (`src/utils/pdfUtils.ts:16-50`). `last == None`
/// is the open-ended `"3-"` form (`Infinity` in the TypeScript).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PdfPageRange {
    pub first: u64,
    pub last: Option<u64>,
}

fn parse_page_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `parsePDFPageRange`: `"5"`, `"1-10"` and the open-ended `"3-"`, pages
/// 1-indexed, `None` for anything malformed.
pub(crate) fn parse_pdf_page_range(pages: &str) -> Option<PdfPageRange> {
    let trimmed = pages.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(open) = trimmed.strip_suffix('-') {
        let first = parse_page_number(open)?;
        return (first >= 1).then_some(PdfPageRange { first, last: None });
    }
    match trimmed.split_once('-') {
        None => {
            let page = parse_page_number(trimmed)?;
            (page >= 1).then_some(PdfPageRange {
                first: page,
                last: Some(page),
            })
        }
        Some((first, last)) => {
            let first = parse_page_number(first)?;
            let last = parse_page_number(last)?;
            if first < 1 || last < 1 || last < first {
                return None;
            }
            Some(PdfPageRange {
                first,
                last: Some(last),
            })
        }
    }
}

/// FileReadTool's `validateInput` page checks (`FileReadTool.ts:418-440`).
fn validate_pdf_pages(pages: &str) -> Result<PdfPageRange> {
    let Some(range) = parse_pdf_page_range(pages) else {
        bail!(
            "Invalid pages parameter: \"{pages}\". Use formats like \"1-5\", \"3\", or \"10-20\". Pages are 1-indexed."
        );
    };
    let range_size = match range.last {
        // Legacy counts the open-ended form as `PDF_MAX_PAGES_PER_READ + 1`,
        // so `"3-"` is always refused by validateInput.
        None => PDF_MAX_PAGES_PER_READ + 1,
        Some(last) => last - range.first + 1,
    };
    if range_size > PDF_MAX_PAGES_PER_READ {
        bail!(
            "Page range \"{pages}\" exceeds maximum of {PDF_MAX_PAGES_PER_READ} pages per request. Please use a smaller range."
        );
    }
    Ok(range)
}

/// `formatFileSize` (`src/utils/format.ts:9-23`) — the tool layer's call site
/// now delegates to the shared owner in [`crate::format`] instead of keeping a
/// seventh copy of the decade arithmetic. Used by the PDF size messages and the
/// Edit `MAX_EDIT_FILE_SIZE` refusal.
pub(crate) fn format_file_size(bytes: u64) -> String {
    crate::format::format_file_size(bytes as f64)
}

/// `/^Pages:\s+(\d+)/m.exec(stdout)` (`src/utils/pdf.ts:129-134`): the line
/// may start anywhere in the output, needs one or more whitespace characters
/// after the colon, and `parseInt` reads the leading digit run.
fn parse_pdfinfo_page_count(stdout: &str) -> Option<u64> {
    static PAGES: OnceLock<regex::Regex> = OnceLock::new();
    let pages = PAGES.get_or_init(|| {
        regex::Regex::new(r"(?m)^Pages:\s+(\d+)").expect("the pdfinfo page-count pattern is static")
    });
    pages.captures(stdout)?.get(1)?.as_str().parse().ok()
}

/// `getPDFPageCount` (`src/utils/pdf.ts:119-135`): `pdfinfo <path>` with a 10 s
/// timeout. Every failure mode legacy folds into `null` is `Ok(None)` here —
/// a missing binary, a non-zero exit, a timeout, output without a parseable
/// `Pages:` line, and a non-numeric capture. Cancellation is the one error
/// that propagates, because this port's spawn helper distinguishes it.
pub(crate) fn get_pdf_page_count(
    path: &Path,
    program: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<u64>> {
    let mut command = Command::new(program);
    command.arg(path);
    get_pdf_page_count_with_command(command, cancelled)
}

fn get_pdf_page_count_with_command(
    mut command: Command,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<u64>> {
    let output = match run_bounded(command, &|| cancelled(), PDFINFO_TIMEOUT) {
        Ok(output) => output,
        Err(error) => {
            if cancelled() {
                return Err(error);
            }
            return Ok(None);
        }
    };
    if !output.status.success() {
        return Ok(None);
    }
    Ok(parse_pdfinfo_page_count(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// `pageCount !== null && pageCount > PDF_AT_MENTION_INLINE_THRESHOLD`
/// (`FileReadTool.ts:949`). `None` means "not over the gate": an unparseable
/// count, a failed `pdfinfo`, or a count of at most ten pages.
pub(crate) fn pdf_page_count_gate(page_count: Option<u64>) -> Option<String> {
    page_count
        .filter(|count| *count > PDF_AT_MENTION_INLINE_THRESHOLD)
        .map(pdf_page_count_error)
}

/// The refusal `FileReadTool.ts:950-954` throws when `pdfinfo` says the file
/// has more than [`PDF_AT_MENTION_INLINE_THRESHOLD`] pages.
pub(crate) fn pdf_page_count_error(page_count: u64) -> String {
    format!(
        "This PDF has {page_count} pages, which is too many to read at once. \
         Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). \
         Maximum {PDF_MAX_PAGES_PER_READ} pages per request."
    )
}

/// `shouldExtractPages` (`FileReadTool.ts:959-960`): extraction is a side
/// effect on every unsupported model, and on a supported one only for files
/// STRICTLY larger than [`PDF_EXTRACT_SIZE_THRESHOLD`].
pub(crate) fn should_extract_pdf_pages(supported: bool, original_size: u64) -> bool {
    !supported || original_size > PDF_EXTRACT_SIZE_THRESHOLD
}

#[derive(Debug)]
pub(crate) struct PdfExtraction {
    pub count: usize,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub output_dir: PathBuf,
    pub pages: Vec<PathBuf>,
    pub original_size: u64,
}

/// Legacy's `getToolResultsDir()` (`src/utils/toolResultStorage.ts:104-106`):
/// `getProjectDir(getOriginalCwd())/getSessionId()/tool-results`. Legacy's
/// `extractPDFPages` creates `pdf-<uuid>` inside it (`src/utils/pdf.ts:218`).
///
/// The three inputs are resolved the same way `main.rs:8211-8225`
/// (`tool_result_budget_dir`) resolves them: the legacy config home, the
/// realpath-spelled cwd, and `api::process_session_id()`. Kept separate from
/// [`extract_pdf_pages`] so the extraction itself takes the directory as a
/// parameter and unit tests never write into the user's home.
fn pdf_tool_results_dir() -> Result<PathBuf> {
    let home =
        crate::session::legacy_config_home().context("could not resolve the legacy config home")?;
    let cwd = std::env::current_dir().context("could not read the process cwd")?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    // `Workspace::resolve_file` canonicalizes, which on Windows yields `\\?\…`;
    // legacy's `getOriginalCwd()` (Node realpath) never carries that prefix.
    let cwd = PathBuf::from(crate::commit_attribution::strip_verbatim(
        &cwd.to_string_lossy(),
    ));
    Ok(crate::mcp::tool_results_dir(
        &crate::session::legacy_project_dir(&home, &cwd),
        &crate::api::process_session_id(),
    ))
}

/// `extractPDFPages` (`src/utils/pdf.ts:179-289`): render the requested pages
/// to JPEG with poppler's `pdftoppm`.
///
/// The program is a parameter so tests can exercise the real spawn and output
/// scan with a stub; production always passes `"pdftoppm"`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn extract_pdf_pages(
    path: &Path,
    range: PdfPageRange,
    program: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PdfExtraction> {
    extract_pdf_pages_range(path, Some(range), program, cancelled, None)
}

/// [`extract_pdf_pages`] with the range optional: `None` is legacy's
/// `extractPDFPages(filePath)` call with no options, i.e. no `-f`/`-l`
/// arguments, every page rendered. The no-`pages` side effect
/// (`FileReadTool.ts:962-977`) uses exactly that form.
fn extract_pdf_pages_range(
    path: &Path,
    range: Option<PdfPageRange>,
    program: &str,
    cancelled: &dyn Fn() -> bool,
    output_root: Option<&Path>,
) -> Result<PdfExtraction> {
    // Open the source before any external process is started. The handle is
    // retained through the bounded snapshot below, so replacing or growing
    // `path` after this point cannot make `pdftoppm` read a different file.
    let source_file =
        fs::File::open(path).with_context(|| format!("could not stat {}", path.display()))?;
    Workspace::ensure_single_link_read(&source_file)
        .with_context(|| format!("could not read {}", path.display()))?;
    let source_metadata = source_file
        .metadata()
        .with_context(|| format!("could not stat {}", path.display()))?;
    let original_size = source_metadata.len();
    if original_size == 0 {
        bail!("PDF file is empty: {}", path.display());
    }
    if original_size > PDF_MAX_EXTRACT_SIZE {
        bail!(
            "PDF file exceeds maximum allowed size for text extraction ({}).",
            format_file_size(PDF_MAX_EXTRACT_SIZE)
        );
    }
    // `isPdftoppmAvailable` (`src/utils/pdf.ts:160-169`): version output goes to
    // stderr on some releases, so either a zero exit or any stderr counts.
    let available = Command::new(program)
        .arg("-v")
        .output()
        .is_ok_and(|output| output.status.success() || !output.stderr.is_empty());
    if !available {
        bail!(
            "pdftoppm is not installed. Install poppler-utils (e.g. `brew install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering."
        );
    }
    // `join(getToolResultsDir(), 'pdf-<uuid>')` (`src/utils/pdf.ts:217-219`).
    // The port keeps the `pdf-` prefix and a process-unique suffix; the
    // directory is NOT removed afterwards, exactly like legacy (nothing in
    // `pdf.ts` or `toolResultStorage.ts` cleans these up).
    //
    // Resolved here, not by the caller, because legacy resolves it at this
    // point too — AFTER the size and `pdftoppm`-availability failures — so a
    // missing home cannot mask an earlier, more specific error.
    let output_dir = create_pdf_output_directory(output_root)?;
    let snapshot_path = output_dir.join("source.pdf");
    write_bounded_pdf_snapshot(source_file, original_size, &snapshot_path)?;
    let result = run_pdf_page_extraction(
        &snapshot_path,
        original_size,
        range,
        program,
        cancelled,
        &output_dir,
    );
    let _ = fs::remove_file(&snapshot_path);
    result
}

fn create_pdf_output_directory(output_root: Option<&Path>) -> Result<PathBuf> {
    let output_root = match output_root {
        Some(root) => root.to_path_buf(),
        None => pdf_tool_results_dir()?,
    };
    let output_dir = output_root.join(format!(
        "pdf-{}-{}",
        std::process::id(),
        PDF_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&output_dir)
        .with_context(|| format!("could not create {}", output_dir.display()))?;
    Ok(output_dir)
}

fn run_pdf_page_extraction(
    snapshot_path: &Path,
    original_size: u64,
    range: Option<PdfPageRange>,
    program: &str,
    cancelled: &dyn Fn() -> bool,
    output_dir: &Path,
) -> Result<PdfExtraction> {
    let prefix = output_dir.join("page");
    let mut command = Command::new(program);
    command.args(["-jpeg", "-r", "100"]);
    // `if (options?.firstPage)` / `if (options?.lastPage && … !== Infinity)`
    // (`src/utils/pdf.ts:224-229`): the no-options call adds neither flag.
    if let Some(range) = range {
        command.args(["-f", &range.first.to_string()]);
        if let Some(last) = range.last {
            command.args(["-l", &last.to_string()]);
        }
    }
    command.arg(&snapshot_path).arg(&prefix);
    let cancel = || cancelled();
    let output = match run_bounded(command, &cancel, PDF_EXTRACT_TIMEOUT) {
        Ok(output) => output,
        Err(error) => return Err(error),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_ascii_lowercase().contains("password") {
            bail!("PDF is password-protected. Please provide an unprotected version.");
        }
        if ["damaged", "corrupt", "invalid"]
            .iter()
            .any(|needle| stderr.to_ascii_lowercase().contains(needle))
        {
            bail!("PDF file is corrupted or invalid.");
        }
        bail!("pdftoppm failed: {stderr}");
    }
    let mut pages: Vec<PathBuf> = fs::read_dir(&output_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jpg"))
        .collect();
    pages.sort();
    if pages.is_empty() {
        bail!("pdftoppm produced no output pages. The PDF may be invalid.");
    }
    Ok(PdfExtraction {
        count: pages.len(),
        output_dir: output_dir.to_path_buf(),
        pages,
        original_size,
    })
}

/// Copy an already-open PDF into a private extraction directory while keeping
/// the source-size limit on the same file handle that was inspected. A child
/// process receives this immutable snapshot instead of reopening the caller's
/// path, closing the metadata/path replacement race around `pdftoppm`.
fn write_bounded_pdf_snapshot(
    source: fs::File,
    metadata_len: u64,
    destination: &Path,
) -> Result<()> {
    if metadata_len == 0 {
        bail!("PDF file is empty");
    }
    if metadata_len > PDF_MAX_EXTRACT_SIZE {
        bail!(
            "PDF file exceeds maximum allowed size for text extraction ({}).",
            format_file_size(PDF_MAX_EXTRACT_SIZE)
        );
    }

    let mut output = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
    {
        Ok(output) => output,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not create {}", destination.display()));
        }
    };
    let mut limited = source.take(PDF_MAX_EXTRACT_SIZE.saturating_add(1));
    let copied = match std::io::copy(&mut limited, &mut output) {
        Ok(copied) => copied,
        Err(error) => {
            let _ = fs::remove_file(destination);
            return Err(error)
                .with_context(|| format!("could not snapshot {}", destination.display()));
        }
    };
    if copied > PDF_MAX_EXTRACT_SIZE {
        let _ = fs::remove_file(destination);
        bail!(
            "PDF file exceeds maximum allowed size for text extraction ({}).",
            format_file_size(PDF_MAX_EXTRACT_SIZE)
        );
    }
    if let Err(error) = output.flush() {
        let _ = fs::remove_file(destination);
        return Err(error)
            .with_context(|| format!("could not flush PDF snapshot {}", destination.display()));
    }
    Ok(())
}

/// The tool result `FileReadTool` maps for a `parts` result
/// (`FileReadTool.ts:679-685`). This string IS the whole `tool_result`
/// `content`: legacy maps a `parts` result to a string (`:679-685`), while the
/// page images travel in the separate `newMessages` turn (`:916-945`) that
/// [`finish_pdf_pages`] queues on `meta_out` — never inside this result and
/// never as paths.
pub(crate) fn pdf_pages_result(path: &Path, extraction: &PdfExtraction) -> String {
    // `Workspace::resolve_file` canonicalizes, which on Windows yields a
    // `\\?\…` verbatim path; legacy's `resolvedFilePath` (Node `path`) never
    // carries that prefix. Strip it here exactly as `read_pdf_document` does,
    // so the model reads the same path legacy prints.
    let display_path = crate::commit_attribution::strip_verbatim(&path.display().to_string());
    format!(
        "PDF pages extracted: {} page(s) from {} ({})",
        extraction.count,
        display_path,
        format_file_size(extraction.original_size)
    )
}

/// The page images legacy reads back after extraction
/// (`FileReadTool.ts:918-937`): each `.jpg` is resized through
/// `maybeResizeAndDownsampleImageBuffer(buffer, buffer.length, 'jpeg')` and
/// becomes one `{type:'image', source:{type:'base64', data, media_type}}`
/// block — the same shape and the same resizer the image `Read` arm uses.
///
/// Returned as content blocks rather than raw wire JSON because these travel in
/// legacy's `newMessages` user turn (`:916-945`), which
/// [`crate::api::RichMessage::meta_blocks`] builds from typed blocks; the
/// Anthropic encoder (`providers::anthropic_blocks`) renders the `source` object.
///
/// Two deliberate differences from [`read_image_result`], both mirroring
/// legacy: the format is forced to `jpeg` (the extraction always writes JPEG),
/// and there is no token-budget step, because the TypeScript calls
/// `maybeResizeAndDownsampleImageBuffer` directly here. A `Fallback` failure
/// still yields a block from the original bytes, exactly as legacy's catch
/// block does; only an `ImageResizeError` propagates, as a tool error string.
pub(crate) fn pdf_page_image_blocks(
    extraction: &PdfExtraction,
) -> Result<Vec<crate::api::ContentBlock>> {
    let mut blocks = Vec::with_capacity(extraction.pages.len());
    for page in &extraction.pages {
        let buffer = read_bounded_pdf_page_image(page)?;
        let (data, media_type) = page_image_bytes(&buffer)?;
        blocks.push(crate::api::ContentBlock::Image(format!(
            "data:image/{media_type};base64,{}",
            crate::image_resizer::encode_base64(&data)
        )));
    }
    Ok(blocks)
}

/// Read one generated JPEG using the same source-byte ceiling as ordinary image
/// reads. The metadata check and cap-plus-one read use the same open file handle,
/// so a page that grows after the metadata check cannot bypass the limit before
/// it reaches the image resizer.
fn read_bounded_pdf_page_image(page: &Path) -> Result<Vec<u8>> {
    let file =
        fs::File::open(page).with_context(|| format!("could not read {}", page.display()))?;
    let file_size = file.metadata()?.len();
    read_bounded_pdf_page_image_from_reader(
        file,
        file_size,
        page,
        crate::image_resizer::MAX_IMAGE_SOURCE_BYTES,
    )
    .with_context(|| format!("could not read {}", page.display()))
}

fn read_bounded_pdf_page_image_from_reader(
    reader: impl Read,
    file_size: u64,
    page: &Path,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::ErrorKind;

    if file_size > max_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!("image source is {file_size} bytes, exceeding the {max_bytes} byte limit"),
        ));
    }

    let capacity = usize::try_from(file_size).map_err(|_| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            "image source size does not fit memory",
        )
    })?;
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "image source grew beyond the {max_bytes} byte limit while reading {}",
                page.display()
            ),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod pdf_page_image_bounds_tests {
    use super::read_bounded_pdf_page_image_from_reader;
    use std::io::{self, Cursor, Read};

    struct GrowingReader {
        remaining: usize,
        consumed: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn page_image_reader_accepts_exact_limit() {
        assert_eq!(
            read_bounded_pdf_page_image_from_reader(
                Cursor::new(b"jpeg"),
                4,
                std::path::Path::new("page.jpg"),
                4,
            )
            .unwrap(),
            b"jpeg"
        );
    }

    #[test]
    fn page_image_reader_rejects_oversized_metadata_before_reading() {
        let mut reader = GrowingReader {
            remaining: 100,
            consumed: 0,
        };
        let error = read_bounded_pdf_page_image_from_reader(
            &mut reader,
            17,
            std::path::Path::new("page.jpg"),
            16,
        )
        .expect_err("metadata past cap should reject");
        assert!(
            error
                .to_string()
                .contains("17 bytes, exceeding the 16 byte limit")
        );
        assert_eq!(reader.consumed, 0);
    }

    #[test]
    fn page_image_reader_detects_growth_after_metadata_with_cap_plus_one_read() {
        let mut reader = GrowingReader {
            remaining: 100,
            consumed: 0,
        };
        let error = read_bounded_pdf_page_image_from_reader(
            &mut reader,
            1,
            std::path::Path::new("page.jpg"),
            16,
        )
        .expect_err("growth after metadata should reject");
        assert!(error.to_string().contains("grew beyond the 16 byte limit"));
        assert_eq!(reader.consumed, 17);
    }
}

/// One extracted page, resized and media-typed. `media_type` is the BARE form
/// (`"jpeg"`), as [`crate::image_resizer::ResizeResult`] reports it; the block
/// above adds the `image/` prefix as legacy does.
fn page_image_bytes(buffer: &[u8]) -> Result<(Vec<u8>, String)> {
    match crate::image_resizer::maybe_resize_and_downsample_image_buffer_native(
        buffer,
        buffer.len(),
        "jpeg",
    ) {
        Ok(resized) => Ok((resized.buffer, resized.media_type)),
        Err(failure) => match failure.kind {
            crate::image_resizer::ResizeFailureKind::Fallback {
                buffer,
                media_type_ext,
            } => Ok((buffer, media_type_ext)),
            crate::image_resizer::ResizeFailureKind::Error(error) => bail!("{}", error.0),
        },
    }
}

/// `Read` on a `.pdf` with `pages` (`FileReadTool.ts:895-945`): extract, then
/// hand back both legacy halves — the `parts` `tool_result` text and the page
/// image blocks, which legacy returns as one separate `isMeta` user message
/// (`:916-945`) and this port queues on `meta_out`.
///
/// `program` is the `pdftoppm` executable and `output_root` is legacy's
/// `getToolResultsDir()`, both parameters for the same reason
/// [`extract_pdf_pages`] takes them: tests drive the real spawn with a stub
/// and never write into the user's home.
pub(crate) fn read_pdf_pages_result(
    path: &Path,
    range: PdfPageRange,
    program: &str,
    cancelled: &dyn Fn() -> bool,
    output_root: Option<&Path>,
    meta_out: &mut Vec<Vec<crate::api::ContentBlock>>,
) -> Result<String> {
    // Never records a text read snapshot (`FileReadTool.ts:895-945`).
    let extraction = extract_pdf_pages_range(path, Some(range), program, cancelled, output_root)?;
    if cancelled() {
        bail!("tool execution cancelled");
    }
    finish_pdf_pages(path, &extraction, cancelled, meta_out)
}

/// Everything the `pages` arm does after `pdftoppm` has run: render the blocks,
/// queue them as the `newMessages` turn, return the text. Split out of
/// [`read_pdf_pages_result`] so the block delivery is reachable on hosts without
/// poppler, where the extraction itself cannot run.
///
/// Legacy keeps the two halves apart: the tool result is the `parts` summary
/// string (`FileReadTool.ts:679-685`) and the page images are one separate
/// `createUserMessage({content: imageBlocks, isMeta: true})`
/// (`:916-945`). The summary therefore never rides in `blocks_out` — putting it
/// in a `tool_result` block array was this port's older shape, and it reached
/// the model as a different message structure than legacy's.
pub(crate) fn finish_pdf_pages(
    path: &Path,
    extraction: &PdfExtraction,
    cancelled: &dyn Fn() -> bool,
    meta_out: &mut Vec<Vec<crate::api::ContentBlock>>,
) -> Result<String> {
    let text = pdf_pages_result(path, extraction);
    let images = pdf_page_image_blocks(extraction)?;
    if cancelled() {
        bail!("tool execution cancelled");
    }
    // `...(imageBlocks.length > 0 && { newMessages: [...] })` (`:934-944`): an
    // extraction that produced no page produces no message at all.
    if !images.is_empty() {
        meta_out.push(images);
    }
    Ok(text)
}

/// `isPDFSupported` (`src/utils/pdfUtils.ts:59`) — false only on claude-3-haiku.
///
/// Legacy gates on the MAIN-LOOP model, i.e. `getMainLoopModel()`;
/// [`read_pdf_document_model`] is the process-wide accessor this port uses in its
/// place, since the model is resolved in `rust/main.rs` before any tool runs.
pub(crate) fn is_pdf_supported(model: &str) -> bool {
    // Catalog-first: the `pdf` bit is false only for `claude-3-haiku` (all
    // version/provider spellings the table recognises). The lookup uses the
    // first-party scope because PDF support is a model-family property and the
    // caller's provider is not available here. An unknown id (including every
    // OpenAI id) keeps the legacy substring rule, which is true.
    crate::model_catalog::capability_or_else(
        model,
        crate::api::ProviderKind::Anthropic,
        crate::model_catalog::ModelCapability::Pdf,
        || legacy_is_pdf_supported(model),
    )
}

/// Pre-catalog `isPDFSupported` (`pdfUtils.ts:59`).
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_is_pdf_supported(model: &str) -> bool {
    !model.to_lowercase().contains("claude-3-haiku")
}

/// The model [`is_pdf_supported`] is decided on.
///
/// Legacy reads `getMainLoopModel()` through a global; this port has no such
/// global that a tool can reach (`main.rs`/`session.rs` are not this lane's), so
/// the same variable legacy publishes the resolved model to —
/// `ANTHROPIC_MODEL`, which `managedEnv.ts:219-221` sets from the selected
/// model — is read here, plus `CODENESS_MODEL`, the spelled-out alias the CLI's
/// own chain prefers. Unset means no haiku, i.e. supported: that is
/// `getDefaultMainLoopModel()`, and no default tier is claude-3-haiku.
fn read_pdf_document_model() -> String {
    ["CODENESS_MODEL", "ANTHROPIC_MODEL"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

/// `if (!isPDFSupported()) throw` (`FileReadTool.ts:979-985`), verbatim.
pub(crate) fn pdf_unsupported_error() -> String {
    format!(
        "Reading full PDFs is not supported with this model. Use a newer model (Sonnet 3.5 v2 or later), \
         or use the pages parameter to read specific page ranges (e.g., pages: \"1-5\", maximum {PDF_MAX_PAGES_PER_READ} pages per request). \
         Page extraction requires poppler-utils: install with `brew install poppler` on macOS or `apt-get install poppler-utils` on Debian/Ubuntu."
    )
}

/// `PDF_TARGET_RAW_SIZE` (`src/constants/apiLimits.ts:54`).
pub(crate) const PDF_TARGET_RAW_SIZE: u64 = 20 * 1024 * 1024;

/// Read exactly one opened PDF handle and reject both an initially oversized
/// file and a file that grew after the metadata snapshot.
fn read_pdf_bytes_from_reader(
    mut reader: impl std::io::Read,
    metadata_len: u64,
    max_bytes: u64,
    display_path: &str,
) -> Result<Vec<u8>> {
    use std::io::Read as _;

    if metadata_len == 0 {
        bail!("PDF file is empty: {display_path}");
    }
    if metadata_len > max_bytes {
        bail!(
            "PDF file exceeds maximum allowed size of {}.",
            format_file_size(max_bytes)
        );
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "PDF file exceeds maximum allowed size of {}.",
            format_file_size(max_bytes)
        );
    }
    Ok(bytes)
}

/// `readPDF` (`src/utils/pdf.ts:34-105`) plus legacy's `case 'pdf'` halves.
///
/// Returns `(text, block)`: the text is
/// `PDF file read: <path> (<size>)` (`FileReadTool.ts:672-678`), which is the
/// WHOLE tool result, and the block is the one `document` block legacy sends as
/// a SEPARATE `isMeta` user message (`:999-1016`) — never part of the
/// `tool_result` content.
///
/// The error strings are `readPDF`'s, with the RESOLVED path (legacy's
/// `resolvedFilePath`) run through [`crate::commit_attribution::strip_verbatim`]
/// for the same `\\?\` reason [`read_image_result`] does it.
pub(crate) fn read_pdf_document(path: &Path) -> Result<(String, crate::api::ContentBlock)> {
    use base64::Engine;
    let display_path = crate::commit_attribution::strip_verbatim(&path.display().to_string());
    let file =
        fs::File::open(path).with_context(|| format!("PDF file is empty: {display_path}"))?;
    Workspace::ensure_single_link_read(&file)
        .with_context(|| format!("could not read {display_path}"))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("PDF file is empty: {display_path}"))?;
    if !metadata.is_file() {
        bail!("PDF file is empty: {display_path}");
    }
    let original_size = metadata.len();
    let bytes =
        read_pdf_bytes_from_reader(file, original_size, PDF_TARGET_RAW_SIZE, &display_path)?;
    // `%PDF-` magic check (`pdf.ts:70-85`): an invalid document block poisons
    // every later request in the session, so legacy refuses it up front.
    if !bytes.starts_with(b"%PDF-") {
        bail!("File is not a valid PDF (missing %PDF- header): {display_path}");
    }
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let text = format!(
        "PDF file read: {display_path} ({})",
        format_file_size(original_size)
    );
    let block = crate::api::ContentBlock::Document {
        media_type: "application/pdf".to_owned(),
        data,
    };
    Ok((text, block))
}

#[cfg(test)]
mod pdf_read_bounds_tests {
    use super::{
        PDF_MAX_EXTRACT_SIZE, PDF_TARGET_RAW_SIZE, read_pdf_bytes_from_reader,
        write_bounded_pdf_snapshot,
    };
    use std::io::{self, Cursor, Read, Write};

    struct GrowingReader {
        remaining: usize,
        consumed: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn pdf_reader_accepts_exact_limit_and_rejects_oversized_metadata() {
        assert_eq!(
            read_pdf_bytes_from_reader(Cursor::new(b"%PDF"), 4, 4, "test.pdf").unwrap(),
            b"%PDF"
        );
        let error = read_pdf_bytes_from_reader(Cursor::new(b"%PDFx"), 5, 4, "test.pdf")
            .expect_err("metadata past cap should reject");
        assert!(error.to_string().contains("maximum allowed size"));
    }

    #[test]
    fn pdf_reader_detects_growth_and_reads_at_most_cap_plus_one() {
        let mut reader = GrowingReader {
            remaining: 100,
            consumed: 0,
        };
        let error = read_pdf_bytes_from_reader(&mut reader, 1, 16, "test.pdf")
            .expect_err("growth after metadata should reject");
        assert!(error.to_string().contains("maximum allowed size"));
        assert_eq!(reader.consumed, 17);
    }

    #[test]
    fn pdf_path_reader_keeps_valid_pdf_and_rejects_sparse_oversize() {
        let directory = tempfile::tempdir().unwrap();
        let valid = directory.path().join("valid.pdf");
        std::fs::write(&valid, b"%PDF-1.7\nfixture").unwrap();
        assert!(
            read_pdf_bytes_from_reader(
                std::fs::File::open(&valid).unwrap(),
                std::fs::metadata(&valid).unwrap().len(),
                PDF_TARGET_RAW_SIZE,
                "valid.pdf",
            )
            .unwrap()
            .starts_with(b"%PDF-")
        );

        let oversized = directory.path().join("large.pdf");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(PDF_TARGET_RAW_SIZE + 1).unwrap();
        let error = read_pdf_bytes_from_reader(
            std::fs::File::open(&oversized).unwrap(),
            std::fs::metadata(&oversized).unwrap().len(),
            PDF_TARGET_RAW_SIZE,
            "large.pdf",
        )
        .expect_err("sparse over-limit PDF should reject");
        assert!(error.to_string().contains("maximum allowed size"));
        assert_eq!(
            std::fs::metadata(&oversized).unwrap().len(),
            PDF_TARGET_RAW_SIZE + 1
        );
    }

    #[test]
    fn pdf_snapshot_uses_open_handle_after_source_path_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.pdf");
        let replacement = directory.path().join("replacement.pdf");
        let snapshot = directory.path().join("snapshot.pdf");
        std::fs::write(&source, b"%PDF-original").unwrap();
        let source_file = std::fs::File::open(&source).unwrap();
        let source_len = source_file.metadata().unwrap().len();
        std::fs::rename(&source, &replacement).unwrap();

        write_bounded_pdf_snapshot(source_file, source_len, &snapshot).unwrap();

        assert_eq!(std::fs::read(&snapshot).unwrap(), b"%PDF-original");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"%PDF-original");
    }

    #[test]
    fn pdf_snapshot_rejects_growth_past_extraction_limit() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.pdf");
        let snapshot = directory.path().join("snapshot.pdf");
        let mut source_file = std::fs::File::create(&source).unwrap();
        source_file.write_all(b"%PDF").unwrap();
        source_file.set_len(PDF_MAX_EXTRACT_SIZE + 1).unwrap();
        let source_file = std::fs::File::open(&source).unwrap();
        let source_len = source_file.metadata().unwrap().len();

        let error = write_bounded_pdf_snapshot(source_file, source_len, &snapshot)
            .expect_err("metadata past extraction cap should reject");
        assert!(error.to_string().contains("maximum allowed size"));
        assert!(!snapshot.exists());
    }
}

/// `Read` on a `.pdf` WITHOUT `pages` (`FileReadTool.ts:948-1016`), in legacy's
/// order:
///
/// 1. `getPDFPageCount` (`:948-955`) and, strictly above
///    [`PDF_AT_MENTION_INLINE_THRESHOLD`], its refusal. A missing/failing
///    `pdfinfo` yields `null` and the gate is simply skipped.
/// 2. `fs.stat` (`:957-958`), whose failure is the tool error.
/// 3. The extraction side effect (`:959-977`): `!isPDFSupported() || size >
///    PDF_EXTRACT_SIZE_THRESHOLD`. The result is only telemetry — success and
///    failure are both discarded, so a missing `pdftoppm` cannot turn the read
///    into an error.
/// 4. `if (!isPDFSupported()) throw` (`:979-985`), AFTER the extraction.
/// 5. `readPDF` (`:987-1016`).
///
/// Programs are parameters for the same reason [`extract_pdf_pages`] takes
/// one; production passes `"pdfinfo"` and `"pdftoppm"`. The model is explicit
/// so this is testable without the process-wide env var (cargo runs these in
/// threads). `meta_out` receives the one `document` block legacy returns in
/// `newMessages` (`:999-1016`).
fn read_pdf_whole_result(
    path: &Path,
    model: &str,
    pdfinfo_program: &str,
    pdftoppm_program: &str,
    cancelled: &dyn Fn() -> bool,
    output_root: Option<&Path>,
    meta_out: &mut Vec<Vec<crate::api::ContentBlock>>,
) -> Result<String> {
    if cancelled() {
        bail!("tool execution cancelled");
    }
    if let Some(error) = pdf_page_count_gate(get_pdf_page_count(path, pdfinfo_program, cancelled)?)
    {
        bail!("{error}");
    }
    let original_size = fs::metadata(path)
        .with_context(|| format!("could not stat {}", path.display()))?
        .len();
    if should_extract_pdf_pages(is_pdf_supported(model), original_size) {
        // `FileReadTool.ts:962-977`: the extraction is a SIDE EFFECT whose
        // result only feeds telemetry; it never surfaces as a tool error. A
        // missing tool-results directory is part of that swallowed failure
        // (`extractPDFPages` catches it and returns `success: false`), so the
        // read proceeds without a directory.
        let _ = extract_pdf_pages_range(path, None, pdftoppm_program, cancelled, output_root);
    }
    if !is_pdf_supported(model) {
        bail!("{}", pdf_unsupported_error());
    }
    let (text, block) = read_pdf_document(path)?;
    if cancelled() {
        bail!("tool execution cancelled");
    }
    meta_out.push(vec![block]);
    Ok(text)
}

/// The numbered text legacy's Read puts on the wire for `content`.
///
/// ## Measured, not inferred
///
/// `.tmp-r50l8-readsem.ts` called the real `FileReadTool.call` and fed the result
/// through `mapToolResultToToolResultBlockParam` under bun, writing
/// `.tmp-vim-probe/r50-l8/_read-semantics.json`. Every row below is that file's
/// `wire` value, and every row is asserted by
/// [`read_output_is_numbered_exactly_as_legacy`]:
///
/// | file bytes | `offset`/`limit` | legacy wire content |
/// |---|---|---|
/// | `"one\ntwo\nthree\n"` | – | `"1\tone\n2\ttwo\n3\tthree\n4\t"` |
/// | `"one\ntwo\nthree"` | – | `"1\tone\n2\ttwo\n3\tthree"` |
/// | `"one\ntwo\nthree\n"` | `offset:0` | `"0\tone\n1\ttwo\n2\tthree\n3\t"` |
/// | `"one\ntwo\nthree\n"` | `offset:2` | `"2\ttwo\n3\tthree\n4\t"` |
/// | `"one\ntwo\nthree\n"` | `limit:2` | `"1\tone\n2\ttwo"` |
/// | `"one\n\nthree\n"` | – | `"1\tone\n2\t\n3\tthree\n4\t"` |
/// | `"one\r\ntwo\r\n"` | – | `"1\tone\n2\ttwo\n3\t"` |
///
/// The format is legacy's `formatFileLines` → `addLineNumbers`
/// (`src/utils/file.ts:290-318`) in the `isCompactLinePrefixEnabled()` branch —
/// `"<number>\t<line>"` — which is the branch that is live by default (the
/// `GrowthBook` killswitch defaults false) and the branch [`EDIT_DESCRIPTION`]
/// tells the model to expect. Four things the table pins that a naive
/// implementation gets wrong:
///
/// 1. **The stamp starts at `offset` as given, not at 1.** `FileReadTool.ts:1052`
///    sets `startLine: offset` from the RAW parameter (default 1) while `:1020`
///    computes the slice index as `offset === 0 ? 0 : offset - 1`, so `offset:0`
///    really does label the first line `0` and `offset:2` labels it `2`.
/// 2. **A trailing newline yields a final empty numbered line.** Legacy walks
///    `indexOf('\n')` and then always pushes the residual fragment
///    (`readFileInRange.ts:165-176`), so `"a\n"` is `["a", ""]` — two lines.
/// 3. **`limit` counts those lines, and the terminator is dropped.**
///    `split_inclusive` cannot be reused here: `take(2)` of
///    `["one\n","two\n","three\n"]` re-joins to `"one\ntwo\n"`, whose trailing
///    newline the numbering pass would read as a third line. So this splits the
///    way legacy splits and re-joins with `\n`, matching
///    `selectedLines.join('\n')`.
/// 4. **A lone `\r` is stripped line-internally and the output is LF-joined**
///    (`readFileInRange.ts:151-155,168-172`), so CRLF input returns normalised
///    text.
///
/// ## The empty case is a `<system-reminder>`, not `""`
///
/// Legacy's `data.file.content` is `""` whenever the selected slice joins to
/// the empty string, but that is not what reaches the model. The mapper
/// (`FileReadTool.ts:696-711`) branches on that falsy content and substitutes
/// one of two warning stubs, so `""` is never the wire text for a successful
/// text Read. Both branches are reproduced by [`empty_read_warning`] and
/// measured against the real `call()` + `mapToolResultToToolResultBlockParam`
/// under bun (`.tmp-r70/probe4.ts`):
///
/// | file bytes | `offset` | legacy wire content |
/// |---|---|---|
/// | `""` | – | `"<system-reminder>Warning: the file exists but is shorter than the provided offset (1). The file has 1 lines.</system-reminder>"` |
/// | `""` | `0` | `"<system-reminder>Warning: the file exists but is shorter than the provided offset (0). The file has 1 lines.</system-reminder>"` |
/// | `"one\ntwo\n"` | `50` | `"<system-reminder>Warning: the file exists but is shorter than the provided offset (50). The file has 3 lines.</system-reminder>"` |
///
/// `startLine` is the RAW parameter defaulted to 1 (`FileReadTool.ts:1052`), the
/// same number the numbering already stamps from, and `totalLines` is the count
/// [`readFileInRange`] reports — which equals `lines.len()` here for every
/// input, including the empty file (`readFileInRange.ts:166-179` pushes the
/// residual fragment and then increments unconditionally, so a zero-byte file is
/// **1** line, not 0). That is why the `totalLines === 0` branch
/// (`FileReadTool.ts:705-706`, "the contents are empty") is unreachable from a
/// real read and an empty file takes the offset branch instead. It is kept
/// because the mapper being ported has it, and because a caller could construct
/// the `0` case directly.
pub(crate) fn render_read_output(
    content: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> String {
    let start_line = offset.unwrap_or(1);
    // `FileReadTool.ts:1020`.
    let line_offset = match offset {
        None | Some(0) => 0,
        Some(line) => line - 1,
    };
    // Selection, the BOM strip, the per-line `\r` strip and the total-line
    // count are the measured `readFileInRange` port in `attachments`
    // (`readFileInRange.ts:128-194`); this mapper owns only the numbering and
    // the empty-slice warning. A `limit` whose `offset + limit` would overflow
    // `usize` is treated as "to the end", which is legacy's `Infinity`.
    let limit = limit.filter(|count| line_offset.checked_add(*count).is_some());
    let range =
        crate::attachments::read_file_in_range_from_str(content, 0.0, line_offset, limit, None);
    // Legacy's mapper branches on the truthiness of the JOINED slice
    // (`FileReadTool.ts:696`, `if (data.file.content)`), not on the line count, so
    // mirror that exactly: `selectedLines.join('\n')` is `""` for `[]` and for
    // `[""]` but `"\n"` for `["", ""]`. Only the falsy case skips the numbering;
    // `["", ""]` really is two blank numbered lines (measured `singleNewline`:
    // file `"\n"` → `"1\t\n2\t"`).
    if range.content.is_empty() {
        // Legacy substitutes a warning stub for the falsy content rather than
        // sending it (`FileReadTool.ts:700-711`); see this function's docs.
        return empty_read_warning(start_line, range.total_lines as usize);
    }
    range
        .content
        .split('\n')
        .enumerate()
        .map(|(index, line)| format!("{}\t{line}", start_line + index))
        .collect::<Vec<_>>()
        .join("\n")
}

fn read_lines(content: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    render_read_output(content, offset, limit)
}

/// Byte budget for one streamed range of a file too large to decode whole.
///
/// The window the model asked for is bounded by its own `limit`; this is the
/// safety net for a caller that asks for a huge `limit` from the top of a
/// multi-gigabyte file or a single line larger than the normal file ceiling.
/// The returned window is still subject to the separate content-token limit.
const MAX_RANGED_READ_BYTES: u64 = 8 * 1024 * 1024;
const RANGED_READ_TRUNCATION_MARKER: &str = "\n\n[read stopped: the requested window exceeded the streamed-read byte budget; pass a smaller limit]";

/// Serve `offset`/`limit` from a file larger than [`FILE_LIMIT_BYTES`] by
/// streaming only the requested window.
///
/// The previous implementation lifted the byte ceiling by decoding the ENTIRE
/// file (`read_utf8(&path, u64::MAX, ..)`) and then sliced the window out of the
/// resulting `String`. That made a one-line peek at the head of a 3 GB log
/// allocate 3 GB and, on a long agent session, OOM the process. This reads
/// forward from the start, keeps at most the byte-budgeted window, and checks
/// cancellation between fixed-size fragments, including while skipping lines.
/// UTF-16 is incrementally transcoded through a fixed-size buffer.
///
/// The snapshot is recorded as a PARTIAL VIEW: the stored text is not the whole
/// file, so `Edit`/`Write` must not treat it as authorization to rewrite. That is
/// the same fail-closed rule an instruction attachment already gets, and it is
/// what legacy does too (a file above its read ceiling cannot be edited through
/// this tool).
fn read_oversized_range(
    path: &Path,
    offset: Option<usize>,
    limit: Option<usize>,
    extension: &str,
    cancelled: &(impl Fn() -> bool + ?Sized),
) -> Result<String> {
    use std::io::{BufReader, Read, Seek};

    let file =
        fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
    Workspace::ensure_single_link_read(&file)
        .with_context(|| format!("could not read {}", path.display()))?;
    let mut reader = BufReader::new(file);
    // A UTF-16 file cannot be streamed line-by-line as UTF-8, so detect from the
    // head and transcode it incrementally before applying the same line logic.
    let mut head = [0u8; 2];
    reader.read_exact(&mut head)?;
    let utf16_little_endian = match &head {
        [0xFF, 0xFE] => Some(true),
        [0xFE, 0xFF] => Some(false),
        _ => None,
    };
    // The two-byte probe above CONSUMED those bytes from the stream. Rewind so
    // the first served line is whole: without this, line 1 was served starting
    // at byte 3 (its first two characters lost) and only re-aligned on the
    // following newline, so every later line looked correct. A file whose head
    // happened to be a UTF-16 BOM took the arm above and never reached here.
    reader.seek(std::io::SeekFrom::Start(0))?;

    let byte_budget = ranged_read_byte_budget(extension);
    let output = if let Some(little_endian) = utf16_little_endian {
        let mut decoded = BufReader::new(Utf16ToUtf8Reader::new(reader, little_endian));
        stream_utf8_range(&mut decoded, offset, limit, byte_budget, cancelled)?
    } else {
        stream_utf8_range(&mut reader, offset, limit, byte_budget, cancelled)?
    };
    validate_content_tokens(&output, extension)?;
    Ok(output)
}

struct Utf16ToUtf8Reader<R> {
    reader: R,
    little_endian: bool,
    pending_byte: Option<u8>,
    pending_high_surrogate: Option<u16>,
    output: Vec<u8>,
    output_offset: usize,
    finished: bool,
}

impl<R> Utf16ToUtf8Reader<R> {
    fn new(reader: R, little_endian: bool) -> Self {
        Self {
            reader,
            little_endian,
            pending_byte: None,
            pending_high_surrogate: None,
            output: Vec::with_capacity(8192 * 3),
            output_offset: 0,
            finished: false,
        }
    }

    fn fill_output(&mut self) -> std::io::Result<()>
    where
        R: std::io::Read,
    {
        use std::io::Error;

        self.output.clear();
        self.output_offset = 0;
        if self.finished {
            return Ok(());
        }
        let mut bytes = [0u8; 8192];
        let prefix = usize::from(self.pending_byte.is_some());
        if let Some(byte) = self.pending_byte.take() {
            bytes[0] = byte;
        }
        let read = self.reader.read(&mut bytes[prefix..])?;
        if read == 0 {
            self.finished = true;
            if self.pending_high_surrogate.is_some() {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-16",
                ));
            }
            if prefix != 0 {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-16",
                ));
            }
            return Ok(());
        }
        let mut length = prefix + read;
        if length % 2 != 0 {
            self.pending_byte = Some(bytes[length - 1]);
            length -= 1;
        }
        let mut index = 0;
        while index < length {
            let pair = [bytes[index], bytes[index + 1]];
            let unit = if self.little_endian {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            };
            index += 2;
            let character = if let Some(high) = self.pending_high_surrogate.take() {
                if !(0xDC00..=0xDFFF).contains(&unit) {
                    return Err(Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stream did not contain valid UTF-16",
                    ));
                }
                let scalar =
                    0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                char::from_u32(scalar).expect("a valid surrogate pair is a Unicode scalar")
            } else if (0xD800..=0xDBFF).contains(&unit) {
                self.pending_high_surrogate = Some(unit);
                continue;
            } else if (0xDC00..=0xDFFF).contains(&unit) {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-16",
                ));
            } else {
                char::from_u32(u32::from(unit)).expect("a non-surrogate UTF-16 unit is valid")
            };
            let mut encoded = [0u8; 4];
            self.output
                .extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
        }
        Ok(())
    }
}

impl<R: std::io::Read> std::io::Read for Utf16ToUtf8Reader<R> {
    fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
        if target.is_empty() {
            return Ok(0);
        }
        while self.output_offset == self.output.len() && !self.finished {
            self.fill_output()?;
        }
        if self.output_offset == self.output.len() {
            return Ok(0);
        }
        let count = target.len().min(self.output.len() - self.output_offset);
        target[..count]
            .copy_from_slice(&self.output[self.output_offset..self.output_offset + count]);
        self.output_offset += count;
        Ok(count)
    }
}

fn ranged_read_byte_budget(extension: &str) -> u64 {
    let max_output_bytes = image_read_max_tokens()
        .saturating_mul(crate::attachments::bytes_per_token_for_file_type(extension));
    max_output_bytes
        .saturating_sub(RANGED_READ_TRUNCATION_MARKER.len() as u64)
        .min(MAX_RANGED_READ_BYTES)
}

fn append_ranged_output(output: &mut Vec<u8>, bytes: &[u8], maximum: usize) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    let required = output
        .len()
        .checked_add(bytes.len())
        .filter(|required| *required <= maximum)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                "ranged output exceeded its byte budget",
            )
        })?;
    if required > output.capacity() {
        output
            .try_reserve_exact(required - output.len())
            .map_err(|error| Error::other(error.to_string()))?;
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn append_ranged_line_prefix(
    output: &mut Vec<u8>,
    line_number: usize,
    preceding_lines: usize,
    maximum: usize,
) -> std::io::Result<()> {
    let mut digits = [0u8; usize::BITS as usize];
    let mut value = line_number;
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }

    if preceding_lines > 0 {
        append_ranged_output(output, b"\n", maximum)?;
    }
    append_ranged_output(output, &digits[start..], maximum)?;
    append_ranged_output(output, b"\t", maximum)
}

fn ranged_line_number_width(mut line_number: usize) -> usize {
    let mut width = 1;
    while line_number >= 10 {
        line_number /= 10;
        width += 1;
    }
    width
}

fn validate_ranged_utf8_fragment(
    mut fragment: &[u8],
    pending: &mut [u8; 4],
    pending_len: &mut usize,
) -> std::io::Result<()> {
    while *pending_len > 0 && !fragment.is_empty() {
        pending[*pending_len] = fragment[0];
        *pending_len += 1;
        fragment = &fragment[1..];
        match std::str::from_utf8(&pending[..*pending_len]) {
            Ok(_) => *pending_len = 0,
            Err(error) if error.error_len().is_some() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                ));
            }
            Err(_) => {}
        }
    }
    match std::str::from_utf8(fragment) {
        Ok(_) => Ok(()),
        Err(error) if error.error_len().is_none() => {
            let incomplete = &fragment[error.valid_up_to()..];
            pending[..incomplete.len()].copy_from_slice(incomplete);
            *pending_len = incomplete.len();
            Ok(())
        }
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )),
    }
}

fn append_valid_ranged_utf8(
    output: &mut Vec<u8>,
    mut fragment: &[u8],
    pending: &mut [u8; 4],
    pending_len: &mut usize,
    maximum: usize,
) -> std::io::Result<()> {
    while *pending_len > 0 && !fragment.is_empty() {
        pending[*pending_len] = fragment[0];
        *pending_len += 1;
        fragment = &fragment[1..];
        match std::str::from_utf8(&pending[..*pending_len]) {
            Ok(_) => {
                append_ranged_output(output, &pending[..*pending_len], maximum)?;
                *pending_len = 0;
            }
            Err(error) if error.error_len().is_some() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                ));
            }
            Err(_) => {}
        }
    }
    match std::str::from_utf8(fragment) {
        Ok(_) => append_ranged_output(output, fragment, maximum),
        Err(error) if error.error_len().is_none() => {
            append_ranged_output(output, &fragment[..error.valid_up_to()], maximum)?;
            let incomplete = &fragment[error.valid_up_to()..];
            pending[..incomplete.len()].copy_from_slice(incomplete);
            *pending_len = incomplete.len();
            Ok(())
        }
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )),
    }
}

fn stream_utf8_range(
    reader: &mut impl std::io::BufRead,
    offset: Option<usize>,
    limit: Option<usize>,
    mut budget: u64,
    cancelled: &(impl Fn() -> bool + ?Sized),
) -> Result<String> {
    let start_line = offset.unwrap_or(1);
    let line_offset = start_line.saturating_sub(1);
    let want = limit.unwrap_or(usize::MAX);
    let output_byte_limit = budget.saturating_add(RANGED_READ_TRUNCATION_MARKER.len() as u64);
    let output_byte_limit = usize::try_from(output_byte_limit).unwrap_or(usize::MAX);
    let mut output = Vec::new();
    if output_byte_limit > 0 {
        output.reserve_exact(output_byte_limit.min(8192));
    }
    let mut output_line_count = 0usize;
    let mut line_no = 1usize;
    let mut saw_any = false;
    let mut truncated_by_budget = false;
    let mut previous_line_ended_with_newline = false;
    while output_line_count < want {
        let selected = line_no > line_offset;
        if selected {
            let output_line_number = start_line.saturating_add(output_line_count);
            let line_overhead = ranged_line_number_width(output_line_number)
                + 1
                + usize::from(output_line_count > 0);
            if budget < line_overhead as u64 {
                truncated_by_budget = true;
                break;
            }
            budget -= line_overhead as u64;
        }
        let mut pending_utf8 = [0u8; 4];
        let mut pending_utf8_len = 0;
        let mut saw_line_bytes = false;
        let mut line_started = false;
        let mut line_start = 0usize;
        let mut eof = false;
        loop {
            if cancelled() {
                bail!("tool execution cancelled");
            }
            let available = reader.fill_buf()?;
            if available.is_empty() {
                eof = true;
                break;
            }
            let fragment = &available[..available.len().min(8192)];
            let fragment_len = fragment
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(fragment.len(), |index| index + 1);
            let consumed = if selected {
                budget.min(fragment_len as u64) as usize
            } else {
                fragment_len
            };
            if consumed == 0 {
                truncated_by_budget = true;
                break;
            }
            let fragment = &fragment[..consumed];
            let ends_line = fragment.last() == Some(&b'\n');
            if selected {
                if !line_started {
                    append_ranged_line_prefix(
                        &mut output,
                        start_line.saturating_add(output_line_count),
                        output_line_count,
                        output_byte_limit,
                    )?;
                    line_start = output.len();
                    line_started = true;
                }
                append_valid_ranged_utf8(
                    &mut output,
                    fragment,
                    &mut pending_utf8,
                    &mut pending_utf8_len,
                    output_byte_limit,
                )?;
            } else {
                // Skipped lines still need the same UTF-8 validation as `read_line`.
                validate_ranged_utf8_fragment(fragment, &mut pending_utf8, &mut pending_utf8_len)?;
            }
            previous_line_ended_with_newline = ends_line;
            if selected {
                budget -= consumed as u64;
            }
            reader.consume(consumed);
            saw_any = true;
            saw_line_bytes = true;
            if ends_line {
                break;
            }
        }
        if pending_utf8_len > 0 {
            if !truncated_by_budget {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                )
                .into());
            }
        }
        if selected && saw_line_bytes {
            if pending_utf8_len == 0 && output.last() == Some(&b'\n') {
                output.pop();
                if output.len() > line_start && output.last() == Some(&b'\r') {
                    output.pop();
                }
            }
            if line_no == 1 && output[line_start..].starts_with("\u{feff}".as_bytes()) {
                output.drain(line_start..line_start + '\u{feff}'.len_utf8());
            }
            output_line_count += 1;
        } else if eof && previous_line_ended_with_newline {
            // `read_file_in_range_from_str` keeps the residual empty fragment
            // after a trailing LF, so `a\n` has a second, blank line.
            if selected {
                append_ranged_line_prefix(
                    &mut output,
                    start_line.saturating_add(output_line_count),
                    output_line_count,
                    output_byte_limit,
                )?;
                output_line_count += 1;
            }
            previous_line_ended_with_newline = false;
        }
        if eof || truncated_by_budget {
            break;
        }
        line_no += 1;
    }

    if !saw_any {
        return Ok(empty_read_warning(start_line, 0));
    }
    if output_line_count == 0 && !truncated_by_budget {
        // offset is past EOF. The exact total is unknown without reading the
        // whole file; say so rather than inventing a number.
        return Ok(format!(
            "<system-reminder>Warning: the file has fewer than {start_line} lines (it is too large to count them all).</system-reminder>"
        ));
    }
    if truncated_by_budget {
        append_ranged_output(
            &mut output,
            RANGED_READ_TRUNCATION_MARKER.as_bytes(),
            output_byte_limit,
        )?;
    }
    Ok(String::from_utf8(output)?)
}

/// The `<system-reminder>` stub legacy's Read mapper substitutes when the
/// selected content is falsy (`FileReadTool.ts:700-711`).
///
/// `start_line` is `data.file.startLine` — the RAW `offset`, defaulted to 1, not
/// the slice index — and `total_lines` is `data.file.totalLines`. Both are
/// taken from the same values the numbered branch stamps, so the reminder and
/// the numbering can never disagree about where the file begins.
///
/// The two strings are legacy's verbatim bytes: no wrapping newline, no
/// indentation, and the sentences end inside the tag. Measured by
/// `.tmp-r70/probe4.ts` against the real `call()` +
/// `mapToolResultToToolResultBlockParam`; see [`render_read_output`]'s table.
fn empty_read_warning(start_line: usize, total_lines: usize) -> String {
    if total_lines == 0 {
        "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>"
            .to_owned()
    } else {
        format!(
            "<system-reminder>Warning: the file exists but is shorter than the provided offset ({start_line}). The file has {total_lines} lines.</system-reminder>"
        )
    }
}

// ─── Edit semantics: legacy's pure helpers, ported verbatim ───
//
// Everything in this block is a transcription of `src/tools/FileEditTool/utils.ts`
// and `src/utils/fileRead.ts`/`file.ts`, kept pure so the hostile cases
// (multiple matches, empty `old_string`, CRLF, curly quotes, deleting text that
// owns the line's newline) are unit-testable without a filesystem.

/// `LineEndingType` (`src/utils/fileRead.ts:18`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineEndings {
    Crlf,
    Lf,
}

/// `detectLineEndingsForString` (`src/utils/fileRead.ts:51-66`), sampled from
/// the first 4096 characters the way `readFileSyncWithMetadata` samples the raw
/// head (`:92`). CRLF only wins when it is the *majority* line ending, so a
/// mostly-LF file with one stray CRLF stays LF — that is legacy's rule, and it
/// decides whether the whole file is rewritten as CRLF on save.
pub(crate) fn detect_line_endings(text: &str) -> LineEndings {
    let head: Vec<char> = text.chars().take(4096).collect();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for (index, character) in head.iter().enumerate() {
        if *character == '\n' {
            if index > 0 && head[index - 1] == '\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    if crlf > lf {
        LineEndings::Crlf
    } else {
        LineEndings::Lf
    }
}

/// `.replaceAll('\r\n','\n')` — the LF-only view `readFileSyncWithMetadata`
/// returns (`src/utils/fileRead.ts:94`) and the view every match is made in.
pub(crate) fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The write half of `writeTextContent` (`src/utils/file.ts:84-98`).
///
/// CRLF is re-applied to the WHOLE document, not only to the edited region:
/// legacy normalises first so a `new_string` that already carries `\r\n` cannot
/// become `\r\r\n`. Skipping this is how a port silently produces a file with
/// mixed line endings — the corruption case this lane exists to close.
pub(crate) fn apply_line_endings(text: &str, endings: LineEndings) -> String {
    match endings {
        LineEndings::Lf => text.to_owned(),
        LineEndings::Crlf => normalize_line_endings(text).replace('\n', "\r\n"),
    }
}

const LEFT_SINGLE_CURLY_QUOTE: char = '\u{2018}';
const RIGHT_SINGLE_CURLY_QUOTE: char = '\u{2019}';
const LEFT_DOUBLE_CURLY_QUOTE: char = '\u{201C}';
const RIGHT_DOUBLE_CURLY_QUOTE: char = '\u{201D}';

/// `normalizeQuotes` (`src/tools/FileEditTool/utils.ts:31-37`).
pub(crate) fn normalize_quotes(text: &str) -> String {
    text.replace(LEFT_SINGLE_CURLY_QUOTE, "'")
        .replace(RIGHT_SINGLE_CURLY_QUOTE, "'")
        .replace(LEFT_DOUBLE_CURLY_QUOTE, "\"")
        .replace(RIGHT_DOUBLE_CURLY_QUOTE, "\"")
}

/// `findActualString` (`src/tools/FileEditTool/utils.ts:73-93`).
///
/// Legacy first tries the literal needle, then retries both sides with curly
/// quotes normalised to straight ones and slices the ORIGINAL text at the same
/// position — so an edit authored with straight quotes applies to a file that
/// uses typographic ones. The slice is by code units in JS; this ports it by
/// characters, which is identical because every normalisation is one character
/// to one character.
pub(crate) fn find_actual_string(file: &str, search: &str) -> Option<String> {
    if file.contains(search) {
        return Some(search.to_owned());
    }
    let normalized_search = normalize_quotes(search);
    let normalized_file = normalize_quotes(file);
    let byte_index = normalized_file.find(&normalized_search)?;
    let char_index = normalized_file[..byte_index].chars().count();
    let length = search.chars().count();
    Some(file.chars().skip(char_index).take(length).collect())
}

/// `isOpeningContext` (`src/tools/FileEditTool/utils.ts:138-154`).
fn is_opening_quote_context(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    matches!(
        chars[index - 1],
        ' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}'
    )
}

/// `applyCurlyDoubleQuotes` (`src/tools/FileEditTool/utils.ts:156-171`).
fn apply_curly_double_quotes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut result = String::with_capacity(text.len());
    for (index, character) in chars.iter().enumerate() {
        if *character == '"' {
            result.push(if is_opening_quote_context(&chars, index) {
                LEFT_DOUBLE_CURLY_QUOTE
            } else {
                RIGHT_DOUBLE_CURLY_QUOTE
            });
        } else {
            result.push(*character);
        }
    }
    result
}

/// `applyCurlySingleQuotes` (`src/tools/FileEditTool/utils.ts:173-199`), including
/// the contraction rule: an apostrophe between two letters is a right quote.
fn apply_curly_single_quotes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut result = String::with_capacity(text.len());
    for (index, character) in chars.iter().enumerate() {
        if *character != '\'' {
            result.push(*character);
            continue;
        }
        let previous = index.checked_sub(1).map(|at| chars[at]);
        let next = chars.get(index + 1).copied();
        let between_letters =
            previous.is_some_and(char::is_alphabetic) && next.is_some_and(char::is_alphabetic);
        result.push(if between_letters {
            RIGHT_SINGLE_CURLY_QUOTE
        } else if is_opening_quote_context(&chars, index) {
            LEFT_SINGLE_CURLY_QUOTE
        } else {
            RIGHT_SINGLE_CURLY_QUOTE
        });
    }
    result
}

/// `preserveQuoteStyle` (`src/tools/FileEditTool/utils.ts:104-136`).
pub(crate) fn preserve_quote_style(old: &str, actual_old: &str, new: &str) -> String {
    if old == actual_old {
        return new.to_owned();
    }
    let has_double = actual_old.contains(LEFT_DOUBLE_CURLY_QUOTE)
        || actual_old.contains(RIGHT_DOUBLE_CURLY_QUOTE);
    let has_single = actual_old.contains(LEFT_SINGLE_CURLY_QUOTE)
        || actual_old.contains(RIGHT_SINGLE_CURLY_QUOTE);
    if !has_double && !has_single {
        return new.to_owned();
    }
    let mut result = new.to_owned();
    if has_double {
        result = apply_curly_double_quotes(&result);
    }
    if has_single {
        result = apply_curly_single_quotes(&result);
    }
    result
}

/// `applyEditToFile` (`src/tools/FileEditTool/utils.ts:206-228`).
///
/// The empty-`new_string` branch is the hostile one and the reason this is not a
/// one-line `replace`: when the text being deleted does not itself end in a
/// newline but the file contains `old_string + "\n"`, legacy deletes that
/// newline too. Without it, deleting a line's contents leaves a stray blank
/// line, which is a silent content corruption relative to legacy.
pub(crate) fn apply_edit_to_file(
    original: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> String {
    if !new_string.is_empty() {
        return if replace_all {
            original.replace(old_string, new_string)
        } else {
            original.replacen(old_string, new_string, 1)
        };
    }
    let search = if !old_string.ends_with('\n') && original.contains(&format!("{old_string}\n")) {
        format!("{old_string}\n")
    } else {
        old_string.to_owned()
    };
    if replace_all {
        original.replace(search.as_str(), "")
    } else {
        original.replacen(search.as_str(), "", 1)
    }
}

/// `FILE_UNEXPECTEDLY_MODIFIED_ERROR` (`FileEditTool/constants.ts:10-11`).
const EDIT_STALE: &str =
    "File has been unexpectedly modified. Read it again before attempting to write it.";
/// `FileWriteTool.ts:216` — legacy keeps a separate constant per writer.
const WRITE_STALE: &str = "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.";
/// `FileEditTool.ts:281` and `FileWriteTool.ts:203` share this wording.
const NOT_READ_YET: &str = "File has not been read yet. Read it first before writing to it.";

/// The read-before-write gate both writers share (`FileEditTool.ts:275-311`,
/// `FileWriteTool.ts:198-219`): no snapshot or a partial view is a refusal, and
/// a snapshot that no longer matches the bytes on disk is a staleness refusal.
///
/// Legacy's staleness test is `lastWriteTime > readTimestamp.timestamp` with a
/// content comparison as the fallback for full reads (Windows mtimes move
/// without content changing). Comparing content directly is that fallback taken
/// unconditionally: identical content is allowed by legacy, different content is
/// refused by both.
fn require_fresh_read(
    workspace: &Workspace,
    path: &Path,
    existing: Option<&str>,
    tool: &str,
) -> Result<()> {
    let Some(content) = existing else {
        return Ok(());
    };
    if !workspace.has_snapshot(path) || workspace.is_partial_view(path) {
        bail!("{NOT_READ_YET}");
    }
    // Legacy compares `readFileState`'s content — which is CRLF-normalised by
    // `readFileSyncWithMetadata` (`src/utils/fileRead.ts:94`) — so a CRLF file
    // read and then edited on an LF needle is NOT a staleness failure. This
    // port's Read arm stores the raw bytes, so the comparison normalises the
    // snapshot; comparing raw against normalised made every CRLF edit look stale.
    let snapshot = workspace.snapshot(path).unwrap_or_default();
    if normalize_line_endings(snapshot) != content {
        bail!(
            "{}",
            if tool == "Edit" {
                EDIT_STALE
            } else {
                WRITE_STALE
            }
        );
    }
    Ok(())
}

/// `MAX_EDIT_FILE_BYTES` (`FileEditTool.ts:84`), a 1 GiB stat-byte guard against
/// OOM — not Read's 1 MiB text cap.

/// `BufferEncoding` as far as the two writers care (`detectEncodingForResolvedPath`,
/// `src/utils/fileRead.ts:20-49`): UTF-16LE only when the file opens with `FF FE`,
/// UTF-8 otherwise — including for the empty file and for a UTF-8 BOM.
///
/// `Utf16Be` is the one non-legacy variant, added so the write half matches the
/// Read half: `Workspace::read_utf8` decodes a `FE FF` file, so an Edit of one
/// must write `FE FF` back. Without it Read succeeded and Edit failed with
/// "write requires UTF-8 text", an asymmetry the model could observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// Keep decoded text in its on-disk form for attribution. Only matching and
/// freshness checks need the LF-normalised view.
pub(crate) struct EditableFile {
    pub raw_content: String,
    pub encoding: FileEncoding,
    pub endings: LineEndings,
}

impl EditableFile {
    /// A whole-file replacement must restore the BOM hidden by Read, including
    /// when Edit fills a blank file. UTF-16 detection depends on that marker.
    fn replacement_content(&self, text: &str) -> String {
        let mut content = apply_line_endings(text, self.endings);
        if self.raw_content.starts_with('\u{feff}') && !content.starts_with('\u{feff}') {
            content.insert(0, '\u{feff}');
        }
        content
    }
}

impl FileEncoding {
    /// The shared decoder's byte-order verdict, so Read and Edit/Write agree.
    fn from_bytes(bytes: &[u8]) -> Self {
        match WorkspaceTextEncoding::detect(bytes) {
            WorkspaceTextEncoding::Utf8 => Self::Utf8,
            WorkspaceTextEncoding::Utf16Le => Self::Utf16Le,
            WorkspaceTextEncoding::Utf16Be => Self::Utf16Be,
        }
    }

    /// The shared codec for this file's byte order — the same enum
    /// `Workspace::read_utf8` decodes with, so the two readers cannot drift.
    fn shared(self) -> WorkspaceTextEncoding {
        match self {
            Self::Utf8 => WorkspaceTextEncoding::Utf8,
            Self::Utf16Le => WorkspaceTextEncoding::Utf16Le,
            Self::Utf16Be => WorkspaceTextEncoding::Utf16Be,
        }
    }

    /// The `fs_operations` encoder for this file's byte order.
    fn text_encoding(self) -> TextEncoding {
        match self {
            Self::Utf8 => TextEncoding::Utf8,
            Self::Utf16Le => TextEncoding::Utf16Le,
            Self::Utf16Be => TextEncoding::Utf16Be,
        }
    }
}

/// The reader both writers use (`readFileSyncWithMetadata`,
/// `src/utils/fileRead.ts:75-98`): detect the encoding from the bytes, decode,
/// and sample line endings before normalising for matching.
///
/// `fs::read_to_string` alone was the port's whole reader, and it *errors* on a
/// UTF-16 file legacy edits happily. Decoding here keeps a file that legacy can
/// edit editable; the matching encoder in [`write_editable_file`] is what stops
/// the decoded text from being written back as UTF-8 — a decode without the
/// encode would be the corruption case rather than the fix.
///
/// Detection AND decoding are delegated to `Workspace::read_utf8`'s shared
/// codec ([`WorkspaceTextEncoding`]) rather than re-spelled here: a local
/// UTF-16LE-only detector was exactly how Read came to understand `FE FF` while
/// Edit did not, so this function can no longer disagree with Read about a
/// file's encoding — or about what counts as valid text. The shared decoder
/// refuses an odd UTF-16 byte count and lone surrogates (it does not repair
/// them), which is the behaviour the writer needs: decoding and then encoding
/// back must not silently change the byte count.
///
/// The shared decoder reports a bare `Utf8Error`/`FromUtf16Error`; only the
/// wrapper is local, so the sentences the tool has always shown keep their
/// shape (`write requires UTF-8 text: …`).
fn read_editable_file(path: &Path) -> Result<EditableFile> {
    let (_, bytes) = read_bounded_file(path, MAX_EDIT_FILE_BYTES)
        .with_context(|| format!("could not read {}", path.display()))?;
    let Some(bytes) = bytes else {
        bail!(
            "File is too large to edit. Maximum editable file size is {}.",
            format_file_size(MAX_EDIT_FILE_BYTES)
        );
    };
    let encoding = FileEncoding::from_bytes(&bytes);
    let text = encoding.shared().decode(&bytes).with_context(|| {
        let reason = match encoding {
            FileEncoding::Utf8 => "is not valid UTF-8".to_owned(),
            // A lone trailing byte means the file is not really UTF-16.
            FileEncoding::Utf16Le | FileEncoding::Utf16Be if bytes.len() % 2 != 0 => {
                "has a UTF-16 BOM but an odd byte length".to_owned()
            }
            FileEncoding::Utf16Le => "is not valid UTF-16LE".to_owned(),
            FileEncoding::Utf16Be => "is not valid UTF-16BE".to_owned(),
        };
        format!("write requires UTF-8 text: {} {reason}", path.display())
    })?;
    // Sampled BEFORE normalisation, exactly like legacy samples the raw head
    // (`:92`): after normalising, every file would look like LF.
    let endings = detect_line_endings(&text);
    Ok(EditableFile {
        raw_content: text,
        encoding,
        endings,
    })
}

/// `writeTextContent` (`src/utils/file.ts:84-98`) plus the encoding half of
/// `writeFileSyncAndFlush_DEPRECATED`: re-encode in the file's own encoding and
/// write through the ported atomic temp + flush + rename path
/// ([`write_file_sync_and_flush`]). The line endings are already restored by
/// [`apply_line_endings`] before this call, matching `writeTextContent`'s order.
fn write_editable_file(path: &Path, content: &str, encoding: FileEncoding) -> Result<()> {
    // `FileEncoding::text_encoding` covers all three byte orders, so a UTF-16BE
    // file decodes and re-encodes with its own `FE FF` marker. Like the LE arm,
    // the BOM is the leading U+FEFF the decoder retained, not an inserted byte.
    // The io error is surfaced unchanged: legacy's `writeTextContent` does not
    // wrap `writeFileSyncAndFlush_DEPRECATED`'s Node error, and callers branch on
    // its `ENOENT`/`EISDIR` text.
    write_file_sync_and_flush(path, content, encoding.text_encoding(), None)?;
    Ok(())
}

/// The whole of legacy's Edit validation and application, in legacy's order
/// (`FileEditTool.ts` `validateInput` at `:137-362`, then `call` at `:387-574`).
///
/// Returns the exact bytes to write and the exact message the model sees.
/// `existing` is the decoded current file, or `None` when the file does
/// not exist — the two cases legacy distinguishes before anything else.
fn edit_file(
    workspace: &Workspace,
    path: &Path,
    file_path: &str,
    input: &Value,
    existing: Option<&EditableFile>,
) -> Result<(String, String)> {
    let old = Workspace::input_str(input, "old_string")?;
    let new = Workspace::input_str(input, "new_string")?;
    // `semanticBoolean` accepts the string literals `"true"`/`"false"`
    // (`src/utils/semanticBoolean.ts:22-29`); a plain `as_bool()` silently
    // treated `"true"` as false, which turned a `replace_all` request into a
    // single-match request.
    let replace_all = Workspace::optional_bool(input, "replace_all")?.unwrap_or(false);
    // `:148-156` — an exact no-op is refused up front, with this exact sentence.
    if old == new {
        bail!("No changes to make: old_string and new_string are exactly the same.");
    }
    let Some(existing) = existing else {
        // `:224-246` — a missing file is reachable only through the
        // empty-`old_string` creation form.
        if old.is_empty() {
            return Ok((new.to_owned(), edit_success_message(file_path, replace_all)));
        }
        // `:230-245`, including the sibling-with-another-extension hint.
        let mut message = format!(
            "File does not exist. Note: your current working directory is {}.",
            workspace.root().display()
        );
        if let Some(similar) = find_similar_file(path) {
            message.push_str(" Did you mean ");
            message.push_str(&similar);
            message.push('?');
        }
        bail!("{message}");
    };
    let normalized = normalize_line_endings(&existing.raw_content);
    let normalized = normalized.as_str();
    // `:249-264` — an empty `old_string` against an existing file is file
    // CREATION, so it may only fill a file whose content is blank.
    if old.is_empty() {
        let body = normalized.strip_prefix('\u{feff}').unwrap_or(normalized);
        if !body.trim().is_empty() {
            bail!("Cannot create new file - file already exists.");
        }
        return Ok((
            existing.replacement_content(new),
            edit_success_message(file_path, replace_all),
        ));
    }
    // `:266-273` — Edit refuses notebooks outright; without this the port would
    // happily rewrite notebook JSON by hand.
    if path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ipynb"))
    {
        bail!("File is a Jupyter Notebook. Use the NotebookEdit tool to edit this file.");
    }
    require_fresh_read(workspace, path, Some(normalized), "Edit")?;
    // `findActualString` (`utils.ts:73-93`) — straight quotes in the request
    // match curly quotes in the file.
    let Some(actual_old) = find_actual_string(normalized, old) else {
        // `:316-327`.
        bail!("String to replace not found in file.\nString: {old}");
    };
    let matches = normalized.matches(actual_old.as_str()).count();
    // `:329-343` — multiple matches without `replace_all` is a hard refusal in
    // legacy, not a first-match replacement.
    if matches > 1 && !replace_all {
        bail!(
            "Found {matches} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {old}"
        );
    }
    // `utils.ts:104-136` — keep the file's typography.
    let actual_new = preserve_quote_style(old, &actual_old, new);
    // `utils.ts:206-228` — deleting a whole line also deletes its newline.
    let updated = apply_edit_to_file(normalized, &actual_old, &actual_new, replace_all);
    // `utils.ts:324-337` — an edit that leaves the document unchanged is
    // refused. This is reachable even after the `old == new` check because
    // quote preservation or the newline-collapsing rule can make a "different"
    // new_string reproduce the original bytes.
    if updated == normalized {
        bail!("Original and edited file match exactly. Failed to apply edit.");
    }
    Ok((
        apply_line_endings(&updated, existing.endings),
        edit_success_message(file_path, replace_all),
    ))
}

/// The success text legacy's mapper produces
/// (`FileEditTool.ts:575-594`): the `replace_all` wording is a different
/// sentence, not the same sentence with a flag.
fn edit_success_message(file_path: &str, replace_all: bool) -> String {
    if replace_all {
        format!(
            "The file {file_path} has been updated. All occurrences were successfully replaced."
        )
    } else {
        format!("The file {file_path} has been updated successfully.")
    }
}

/// The same staleness check as [`require_fresh_read`], repeated immediately
/// before the write.
///
/// This is now [`Workspace::verify_unchanged`], the shared function, not a local
/// copy: that function was fixed to decode UTF-16 and to compare in the
/// LF-normalised view `readFileSyncWithMetadata` produces, which is exactly what
/// this arm needs. It used to be duplicated here because the shared one decoded
/// with `fs::read_to_string` (so it could not read the UTF-16LE files this arm
/// now edits) and compared raw bytes against a normalised snapshot.
///
/// Runs before any byte is written, so a refusal leaves the file untouched.
fn verify_still_fresh(workspace: &Workspace, path: &Path, tool: &str) -> Result<()> {
    workspace.verify_unchanged(path, tool)
}

/// Execute a `Read`, `Edit` or `Write` call.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn execute(workspace: &mut Workspace, name: &str, input: &Value) -> Result<String> {
    execute_capturing_blocks(
        workspace,
        name,
        input,
        &|| false,
        &mut None,
        &mut Vec::new(),
    )
}

/// Execute a `Read`, `Edit` or `Write` call and return only its text content.
///
/// The image arm's blocks and metadata note are dropped here; callers that build
/// a `ToolResult` must use [`execute_capturing_blocks`] instead, or pixels never
/// reach the wire and the coordinate note never reaches the model.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn execute_with_cancel(
    workspace: &mut Workspace,
    name: &str,
    input: &Value,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    execute_capturing_blocks(
        workspace,
        name,
        input,
        cancelled,
        &mut None,
        &mut Vec::new(),
    )
}

/// Same as [`execute_with_cancel`], but additionally hands back the two things
/// legacy returns beside the result: the wire blocks it puts in the
/// `tool_result` `content` array (`FileReadTool.ts:656-668`) and the separate
/// `isMeta` user messages it returns as `newMessages`.
///
/// `blocks_out` is set to `Some(..)` by the one arm whose legacy `tool_result` is
/// an ARRAY rather than a string: the image `Read` arm (`FileReadTool.ts:656-668`).
/// Both PDF arms leave it untouched, because legacy's PDF tool_result is the
/// `pdf` / `parts` summary STRING (`:672-685`) and their blocks travel in
/// `newMessages` instead: `meta_out` receives the text note from the image arm
/// (`:879-890`), the page-image array from `.pdf` + `pages` (`:916-945`) and the
/// one `document` block from a whole-document read (`:999-1016`). The notebook
/// `Read` arm also sets `blocks_out`: its legacy `tool_result` `content` is the
/// mapped cell array (`src/utils/notebook.ts:188-215`), not a string. Every other
/// arm (`Edit`, `Write`, text `Read`) leaves both exactly as the caller found
/// them, so the string `content` stays the whole result for them.
/// Both are out-parameters rather than second return values because this
/// function's other callers — the tests below and the string wrappers — want
/// only the text, and a tuple would have forced `.0` onto all of them.
pub(crate) fn execute_capturing_blocks(
    workspace: &mut Workspace,
    name: &str,
    input: &Value,
    cancelled: &dyn Fn() -> bool,
    blocks_out: &mut Option<Vec<Value>>,
    meta_out: &mut Vec<Vec<crate::api::ContentBlock>>,
) -> Result<String> {
    if cancelled() {
        bail!("tool execution cancelled");
    }
    let path = workspace.resolve_file(input)?;
    // Team-memory secret guard, at the point legacy puts it: the first check in
    // `validateInput`, before the deny-rule lookup, the read-before-write
    // requirement and any write. `src/tools/FileWriteTool/FileWriteTool.ts:157`
    // and `src/tools/FileEditTool/FileEditTool.ts:144` both
    // `return { result: false, message: secretError, errorCode: 0 }` — a hard
    // block, never a warning — so this bails with legacy's exact text and
    // touches no filesystem state beyond what `resolve_file` already did.
    //
    // The scanned text is the INCOMING string, not the merged document:
    // FileEditTool passes `new_string`. Matching that is deliberate — an edit
    // that merely leaves an existing secret in place is not refused, only
    // introducing one is. See the parity contract in `rust/tools/team.rs`.
    team_mem_secret_guard(workspace, &path, name, input)?;
    let lock = path_lock(&path)?;
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("tool path lock is poisoned"))?;
    if cancelled() {
        bail!("tool execution cancelled");
    }
    match name {
        "Read" => {
            // `offset` and `limit` are NOT the same field in legacy:
            // `FileReadTool.ts:230` is `z.number().int().nonnegative()` while
            // `:233` is `z.number().int().positive()`. Measured against the real
            // schema (`.tmp-r50l1-parse.ts`): `offset:0` parses, `offset:-1` and
            // `offset:1.5` do not; `limit:0` does not parse either. So `offset`
            // takes the non-negative reader and `limit` keeps the positive one —
            // a single `positive_usize` for both silently made legal `offset:0`
            // an error.
            let offset = Workspace::non_negative_usize(input, "offset")?;
            // `limit` must stay positive, but legacy's `semanticNumber` coerces
            // a numeric string the same way it does for `offset`. Reading it
            // with the number-only `positive_usize` rejected a perfectly valid
            // `limit: "200"` that the model can emit. Parse as a
            // non-negative integer, then require it to be positive.
            let limit = Workspace::non_negative_usize(input, "limit")?;
            if limit == Some(0) {
                bail!("limit must be a positive integer");
            }
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Page ranges affect PDF reads; optional strings on other files
            // must not prevent an otherwise valid read.
            let pages = Workspace::optional_str(input, "pages")?
                .filter(|_| extension == "pdf")
                .map(validate_pdf_pages)
                .transpose()?;
            // Dedup (`FileReadTool.ts:523-573`), at legacy's position: before any
            // content is loaded, and before the notebook/image/PDF dispatch — a
            // hit returns only the stub, so nothing is read and no instruction
            // read target is enqueued (legacy returns before
            // `nestedMemoryAttachmentTriggers.add` at `:1038`).
            //
            // The killswitch `tengu_read_dedup_killswitch` (`:536-543`) defaults
            // to FALSE, i.e. dedup enabled, which is legacy's third-party
            // default (`:533-535`). GrowthBook is not wired in this build, so
            // the flag is passed as a literal `false` here on purpose — no config
            // key is invented to stand in for a feature flag that cannot be read.
            if workspace.read_is_unchanged(&path, offset.unwrap_or(1), limit, false) {
                return Ok(FILE_UNCHANGED_STUB.to_owned());
            }
            // `FileReadTool.ts:821-863` — the notebook arm, which legacy runs
            // BEFORE the image and text arms. Without it a `.ipynb` fell through
            // to `read_utf8` below and the model received the raw JSON with line
            // numbers, although [`READ_DESCRIPTION`] promises "returns all cells
            // with their outputs".
            if extension == "ipynb" {
                let raw_path = Workspace::input_str(input, "file_path")?;
                let super::notebook::NotebookRead { text, cells } =
                    super::notebook::read_for_tool(&path)?;
                // `FileReadTool.ts:824-838`: the size gate and the token check
                // both run over `jsonStringify(cells)`, the PROCESSED cells,
                // against `maxSizeBytes` (`MAX_OUTPUT_SIZE` by default) and
                // `maxTokens`.
                let cells_json = super::notebook::cells_json(&cells);
                let cells_json_bytes = cells_json.len() as u64;
                if cells_json_bytes > crate::attachments::MAX_OUTPUT_SIZE {
                    bail!(super::notebook::notebook_too_large_message(
                        cells_json_bytes,
                        raw_path
                    ));
                }
                validate_content_tokens(&cells_json, &extension)?;
                if cancelled() {
                    bail!("tool execution cancelled");
                }
                // Snapshot the RAW decoded text, not `cellsJson`: this port's
                // `notebook::execute` compares `workspace.snapshot(&path)`
                // against the decoded file text (legacy compares mtime instead,
                // `NotebookEditTool.ts:230`), so recording the processed JSON
                // would make every post-Read notebook edit report a stale file.
                let mtime_ms = file_mtime_ms(&path);
                workspace.record_read_range(
                    path.clone(),
                    text,
                    offset.unwrap_or(1),
                    limit,
                    mtime_ms,
                );
                workspace.enqueue_instruction_read_target(path);
                // `mapNotebookCellsToToolResult` (`src/utils/notebook.ts:188-215`)
                // replaces the string content with the merged text+image block
                // array, exactly like the image arm's `FileReadTool.ts:656-668`.
                let blocks = super::notebook::cells_to_blocks(&cells);
                let summary = super::flatten_blocks_to_text(&blocks);
                *blocks_out = Some(blocks);
                return Ok(summary);
            }
            if extension == "pdf" {
                if let Some(range) = pages {
                    // `None` lets the extraction resolve legacy's
                    // `getToolResultsDir()` itself; a failure is the pages
                    // arm's tool error, like legacy's `extractPDFPages`.
                    return read_pdf_pages_result(
                        &path, range, "pdftoppm", cancelled, None, meta_out,
                    );
                }
                // No `pages`: `FileReadTool.ts:948-1016` in legacy's exact
                // order — the `pdfinfo` page-count gate, the extraction side
                // effect for large/unsupported-model files, the model throw,
                // then the whole-document read. Without this arm control fell
                // through to `read_utf8`, which refuses every real PDF as
                // binary — the read that legacy answers most often.
                //
                // The block rides in `newMessages` (`:999-1016`), NOT in the
                // tool result: the mapped result is the metadata string at
                // `:672-678`. So `blocks_out` stays `None` and the block leaves
                // as its own `isMeta` user turn (`toolExecution.ts:1566-1570`).
                return read_pdf_whole_result(
                    &path,
                    &read_pdf_document_model(),
                    "pdfinfo",
                    "pdftoppm",
                    cancelled,
                    // `None`: the side effect resolves legacy's
                    // `getToolResultsDir()` itself and swallows any failure;
                    // only the model/document errors surface.
                    None,
                    meta_out,
                );
            }
            // `FileReadTool.ts:866` — the image dispatch, ahead of any text
            // read. Legacy reaches it on the extension set alone and then never
            // applies the text `maxSizeBytes` cap (`:867-868`), so this must
            // come before `read_utf8`, which enforces exactly that cap and
            // would otherwise reject a 300 KB PNG outright.
            if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
                let (output, blocks, meta_note) = read_image_result(&path)?;
                if cancelled() {
                    bail!("tool execution cancelled");
                }
                // Legacy's `case 'image'` (`FileReadTool.ts:656-668`) puts an
                // ARRAY holding one image block in the tool_result `content`, so
                // this is the one arm in the tree whose wire content is not its
                // text content. Handed up through the out-parameter because
                // `try_execute` returns `Result<String>` (the second wall); the
                // dispatcher attaches it to `ToolResult::content_blocks`.
                *blocks_out = Some(blocks);
                // ...and `:879-890` returns the coordinate note as a separate
                // `isMeta` user message. That is a SECOND message, not result
                // text, so it leaves through its own out-parameter and the loop
                // pushes it AFTER the tool results (`toolExecution.ts:1566-1570`).
                // Legacy appends to `newMessages` once per call, and a batch can
                // hold several image reads, so this is a queue rather than a slot.
                // The note is its own one-text-block message.
                if let Some(note) = meta_note {
                    meta_out.push(vec![crate::api::ContentBlock::Text(note)]);
                }
                // No `record_read`: legacy sets `readFileState` only on the
                // text (`:1032-1037`) and notebook (`:842-847`) arms, so an
                // image read must not seed a content snapshot an Edit could
                // later compare against. Also NOT done here, and noted rather
                // than changed: legacy does add the path to
                // `nestedMemoryAttachmentTriggers` for images (`:870`), whose
                // closest Rust analogue is
                // `Workspace::enqueue_instruction_read_target` — that trigger
                // feeds the attachment subsystem, not this one, so changing it
                // is out of this lane's ownership. See `.lane/next-site.md`.
                return Ok(output);
            }
            // `readFileInRange.ts:95-102`: when no `limit` is given the byte cap
            // gates the WHOLE FILE and throws `FileTooLargeError`; the model
            // sees that sentence, not the generic `read_utf8` ceiling. A caller
            // that supplies a `limit` passes `undefined` for `maxBytes`
            // (`FileReadTool.ts:1022-1027`), so the explicit-range read must
            // NOT be gated on the whole-file byte cap.
            //
            // The previous implementation checked the cap only when `limit`
            // was absent, then unconditionally called
            // `Workspace::read_utf8(&path, FILE_LIMIT_BYTES, ..)`, whose own
            // `metadata.len() > limit_bytes` guard re-applied the same ceiling.
            // A 1.1 MiB file read with `offset`+`limit` therefore failed with
            // "Read requires a file of at most 1 MiB" — the very sentence whose
            // remedy (supply offset/limit) could not work. Ranged reads now
            // bypass the ceiling; the unlimited read keeps the explicit
            // `FileTooLargeError`.
            let oversized = fs::metadata(&path)
                .ok()
                .filter(|metadata| metadata.is_file() && metadata.len() > FILE_LIMIT_BYTES);
            let content = match (limit, oversized) {
                (None, Some(metadata)) => {
                    let error = crate::attachments::FileTooLargeError {
                        size_in_bytes: metadata.len() as f64,
                        max_size_bytes: FILE_LIMIT_BYTES as f64,
                    };
                    bail!("{error}");
                }
                // A ranged read of an oversized file: serve the caller's
                // window WITHOUT materializing the file.
                //
                // This arm used to call `Workspace::read_utf8(&path, u64::MAX, ..)`,
                // which lifts the ceiling by reading and decoding the ENTIRE file
                // into memory before `read_lines` slices twenty lines out of it.
                // `Read(offset: 1, limit: 20)` on a 3 GB log therefore allocated
                // 3 GB (and OOM'd the session). The window is bounded by
                // `MAX_RANGED_READ_BYTES` below, and `limit` still bounds the
                // returned lines, so memory stays proportional to what the model
                // asked for plus one line.
                (Some(_), Some(_)) => {
                    let output = read_oversized_range(&path, offset, limit, &extension, cancelled)?;
                    // The served text is a window, not the file. Record it as a
                    // PARTIAL VIEW so a later `Edit`/`Write` is refused with
                    // "Read it first" instead of being authorized against a
                    // snapshot that omits 99% of the file.
                    if extension != "pdf" {
                        workspace.record_instruction_attachment(path.clone(), output.clone(), true);
                    }
                    return Ok(output);
                }
                _ => Workspace::read_utf8(&path, FILE_LIMIT_BYTES, "Read")?,
            };
            let mut output = read_lines(&content, offset, limit);
            if validate_content_tokens(&output, &extension).is_err() {
                // Serve a bounded first window instead of hard-erroring: the
                // model asked for this slice explicitly, and a refusal here
                // costs a retry round while teaching it nothing about where
                // the content it needs lives. The window is recorded as a
                // PARTIAL view (like the oversized ranged arm above) so a
                // later Edit is not authorized against content never shown.
                let effective_max_tokens = image_read_max_tokens();
                let total_tokens =
                    crate::attachments::rough_token_count_for_file_type(&output, &extension);
                let budget_chars = (effective_max_tokens as usize).saturating_mul(4);
                let mut truncated: String = output.chars().take(budget_chars).collect();
                if let Some(newline) = truncated.rfind('\n') {
                    if newline > budget_chars / 2 {
                        truncated.truncate(newline);
                    }
                }
                truncated.push_str(&format!(
                    "\n\n[...truncated: the selected slice is about {total_tokens} tokens; showing the first ~{effective_max_tokens}. Use Read with offset/limit for later portions, or search for specific content.]\n"
                ));
                if extension != "pdf" {
                    workspace.record_instruction_attachment(path.clone(), truncated.clone(), true);
                }
                return Ok(truncated);
            }
            if cancelled() {
                bail!("tool execution cancelled");
            }
            // A media read must not seed the text snapshot. The image arm above
            // returns early, so `png|jpg|jpeg|gif|webp` can no longer reach here
            // and the set has been narrowed to the one case that still can: a
            // `.pdf` whose bytes happen to decode as UTF-8, which must not be
            // recorded as a text read just because they decoded. Images record
            // nothing at all, which is legacy's shape (`readFileState` is set
            // only on the text `FileReadTool.ts:1032` and notebook `:842` arms)
            // and is pinned by `an_image_read_records_no_text_snapshot`.
            if extension != "pdf" {
                // `FileReadTool.ts:1032-1037` stores the served range and the
                // floored mtime alongside the content, which is what arms the
                // dedup branch above. `offset` is the RAW parameter with legacy's
                // `= 1` default, and `limit` is whatever the caller gave (both
                // compared exactly on the next read).
                let mtime_ms = file_mtime_ms(&path);
                workspace.record_read_range(
                    path.clone(),
                    content,
                    offset.unwrap_or(1),
                    limit,
                    mtime_ms,
                );
                workspace.enqueue_instruction_read_target(path);
            }
            // `FileReadTool.ts:698-702`: the mapper appends the cyber-risk
            // reminder to the text arm only when `data.file.content` (the
            // selected slice) is truthy. Appended AFTER `record_read_range`,
            // because legacy stores the raw content in `readFileState` and a
            // reminder in the snapshot would corrupt the Edit staleness check.
            append_file_read_mitigation(&mut output, mitigation_model().as_deref());
            Ok(output)
        }
        "Edit" | "Write" => {
            let file_path = Workspace::input_str(input, "file_path")?.to_owned();
            // Legacy reads through `readFileSyncWithMetadata`, i.e. the WHOLE
            // file. `FileEditTool` caps that at 1 GiB of stat bytes
            // (`MAX_EDIT_FILE_SIZE`, `FileEditTool.ts:84`) — not at Read's 1 MiB
            // text cap, which this arm used to inherit and which made a 1.1 MiB
            // file uneditable although legacy edits it.
            if name == "Edit" {
                if let Ok(metadata) = fs::metadata(&path) {
                    if metadata.is_file() && metadata.len() > MAX_EDIT_FILE_BYTES {
                        bail!(
                            "File is too large to edit ({}). Maximum editable file size is {}.",
                            format_file_size(metadata.len()),
                            format_file_size(MAX_EDIT_FILE_BYTES)
                        );
                    }
                }
            }
            let existing = if path.exists() {
                // A streamed window cannot authorize either writer. Refuse before
                // decoding up to 1 GiB of a file we already know we cannot edit.
                if workspace.is_partial_view(&path) {
                    bail!("{NOT_READ_YET}");
                }
                Some(read_editable_file(&path)?)
            } else {
                None
            };
            let encoding = existing
                .as_ref()
                .map(|file| file.encoding)
                .unwrap_or(FileEncoding::Utf8);
            let (new_content, message) = if name == "Edit" {
                edit_file(workspace, &path, &file_path, input, existing.as_ref())?
            } else {
                let content = Workspace::input_str(input, "content")?;
                match existing.as_ref() {
                    // `FileWriteTool.ts:198-219` — the same read gate, with the
                    // Write tool's own staleness sentence.
                    Some(file) => {
                        let normalized = normalize_line_endings(&file.raw_content);
                        require_fresh_read(workspace, &path, Some(&normalized), "Write")?;
                        (
                            file.replacement_content(content),
                            format!("The file {file_path} has been updated successfully."),
                        )
                    }
                    // A brand-new file has no convention to preserve, so the
                    // model's `content` is written as given.
                    None => (
                        content.to_owned(),
                        format!("File created successfully at: {file_path}"),
                    ),
                }
            };
            // Serialize the final comparison and replacement as one operation.
            // A process arriving after release must check its own snapshot again.
            {
                #[cfg(windows)]
                let _commit_guard = super::workspace::reserve_file_commit(&path, name)?;
                verify_still_fresh(workspace, &path, name)?;
                write_editable_file(&path, &new_content, encoding)?;
            }
            // Commit attribution: legacy calls this "after Edit/Write tool
            // completes" (`src/utils/commitAttribution.ts:400`). Placed after the
            // write succeeds and before `record_read` (which moves `path` and
            // `new_content`), so a failed or bailed write records nothing.
            //
            // `existing` is `None` exactly when the file did not exist a moment
            // ago, which is legacy's creation case (`:439`, a modification from
            // `""`). The mtime is `getFileMtime`'s real `stat` (`:387-396`), with
            // `now_ms()` as its documented fallback; nothing here invents a clock.
            //
            // DEVIATION, deliberate: the key comes from the RESOLVED path, not the
            // model's `file_path` string. Legacy keys by whatever it was handed and
            // accepts the resulting trap (`./a.ts` and `a.ts` become distinct keys
            // for one file, `commit_attribution.rs:300-302`). In this port a
            // relative `file_path` resolves against `workspace.root`, not the
            // process cwd, so passing it through verbatim would key by a base that
            // normalization does not know — one file could then accrue several
            // contributions under several keys. Resolved-path keying gives one key
            // per file, and is pinned by
            // `attribution_relative_and_absolute_input_share_one_key`.
            let attr_key = crate::commit_attribution::strip_verbatim(&path.to_string_lossy());
            let attr_mtime = crate::commit_attribution::get_file_mtime(
                &path.to_string_lossy(),
                crate::commit_attribution::now_ms(),
            );
            match existing.as_ref() {
                Some(old_file) => {
                    crate::commit_attribution::record_file_modification(
                        &attr_key,
                        &old_file.raw_content,
                        &new_content,
                        attr_mtime,
                    );
                }
                None => {
                    crate::commit_attribution::record_file_creation(
                        &attr_key,
                        &new_content,
                        attr_mtime,
                    );
                }
            }
            workspace.record_read(path, new_content);
            Ok(message)
        }
        other => bail!("tool {other} is unavailable"),
    }
}

/// Refuse a Write/Edit that would introduce a secret into team memory, at the
/// point legacy's `validateInput` does it.
///
/// Returns `Ok(())` for every case legacy returns `null` from
/// `checkTeamMemSecrets`, which includes the measured default: opt-in unset means
/// no team root, so no scanning and no behaviour change for any user today.
/// `feature('TEAMMEM')` is a `bun:bundle` BUILD flag that compiles false in this
/// restore (`.tmp-vim-probe/teammem-gate-probe.ts` prints `TEAMMEM=off`; its
/// captured `teammem-gate-off.json` / `teammem-gate-on.json` pair shows the
/// guard inert by default and firing under `--feature=TEAMMEM`), so
/// inert-by-default IS the parity behaviour. **Wiring this does not turn a
/// security feature on by default** — `CODENESS_TEAM_MEMORY_DIR` is what turns it
/// on, and nobody should infer coverage from the presence of the call.
///
/// `Read` is skipped outright: legacy's guard lives in the two write tools only.
fn team_mem_secret_guard(
    workspace: &Workspace,
    path: &Path,
    name: &str,
    input: &Value,
) -> Result<()> {
    if !matches!(name, "Edit" | "Write") {
        return Ok(());
    }
    // The scanned text is the INCOMING string, not the merged document:
    // `FileEditTool.ts:144` passes `new_string`. Matching that is deliberate — an
    // edit that merely leaves an existing secret in place is not refused, only
    // introducing one is. A missing or non-string key is the caller's error to
    // report with legacy's own wording, so do not pre-empt it by scanning nothing.
    let text = match name {
        "Write" => input.get("content").and_then(Value::as_str),
        _ => input.get("new_string").and_then(Value::as_str),
    };
    let Some(text) = text else {
        return Ok(());
    };
    // Read the opt-in last so a clean early return above costs nothing, and read
    // it here rather than in `prompt_memory` because `tools::team` is private to
    // `tools` — this is the one place that can name `TEAM_MEMORY_DIR_ENV`, so the
    // spelling of the variable exists in exactly one module.
    let raw = std::env::var(super::team::TEAM_MEMORY_DIR_ENV).ok();
    let Some(root) = crate::prompt_memory::team_mem_root_for_session(
        &project_root_for(workspace.roots(), path),
        raw.as_deref(),
    ) else {
        return Ok(());
    };
    // `resolve_file` hands the caller a *canonicalized* path (it resolves the
    // parent's symlinks so a write cannot escape a granted root), while the
    // resolved root is lexical, exactly like legacy's `resolve()`+
    // `getTeamMemPath()` pair. Those two spellings can denote the SAME directory
    // differently — a junction or 8.3-shortened config home — and comparing them
    // lexically alone would then silently disable the guard over the whole tree,
    // the leak direction. So the guard runs against the real location too when it
    // canonicalizes to something else. This only ever adds a refusal, never
    // removes one, and two paths that canonicalize together are the same
    // directory, so an extra refusal is a correct one.
    let mut roots = vec![root.clone()];
    if let Some(real) = fs::canonicalize(&root).ok() {
        if !roots.contains(&real) {
            roots.push(real);
        }
    }
    for root in &roots {
        if let Some(message) = super::team::check_team_mem_secrets(path, text, Some(root)) {
            // Legacy's `{result: false, message: secretError, errorCode: 0}`: the
            // write is refused outright and the message is the entire
            // user-visible text, not a prefix of a longer explanation.
            bail!("{message}");
        }
    }
    Ok(())
}

/// The project root a resolved write path belongs to, for the project-scoped
/// `getTeamMemPath()` resolution. `resolve_file` guarantees the path sits inside
/// one of the workspace roots, so the match is by prefix; an unmatched path falls
/// back to the primary root, because the legacy memoize key is the *project* root
/// (`src/memdir/paths.ts:234`, the `getAutoMemPath` key function), never the
/// directory a write happens to land in.
fn project_root_for(roots: &[PathBuf], path: &Path) -> PathBuf {
    roots
        .iter()
        .find(|root| path.starts_with(root))
        .cloned()
        .unwrap_or_else(|| roots.first().cloned().unwrap_or_default())
}

#[cfg(test)]
mod text_file_regressions {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[cfg(windows)]
    #[test]
    fn competing_commit_refuses_create_and_update_without_touching_bytes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("file.txt");
        let mut workspace = Workspace::new(root.path(), &[])?;
        let write = json!({"file_path": "file.txt", "content": "new"});
        let edit = json!({"file_path": "file.txt", "old_string": "old", "new_string": "new"});
        let other = super::super::workspace::reserve_file_commit(&path, "Write")?;
        let error = execute(&mut workspace, "Write", &write).unwrap_err();
        assert_eq!(error.to_string(), WRITE_STALE);
        assert!(!path.exists());
        assert!(!workspace.has_snapshot(&path));

        let bytes = "\u{feff}old\r\n".as_bytes();
        fs::write(&path, bytes)?;
        execute(&mut workspace, "Read", &json!({"file_path": "file.txt"}))?;
        for (tool, input, expected) in [("Edit", &edit, EDIT_STALE), ("Write", &write, WRITE_STALE)]
        {
            let error = execute(&mut workspace, tool, input).unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert_eq!(fs::read(&path)?, bytes);
            assert_eq!(workspace.snapshot(&path), Some("\u{feff}old\r\n"));
        }
        drop(other);
        execute(&mut workspace, "Edit", &edit)?;
        assert_eq!(fs::read(&path)?, "\u{feff}new\r\n".as_bytes());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn failed_replace_releases_commit_and_preserves_snapshot_for_retry() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir()?;
        let path = root.path().join("file.txt");
        fs::write(&path, "before")?;
        let mut workspace = Workspace::new(root.path(), &[])?;
        let input = json!({"file_path": "file.txt", "content": "after"});
        execute(&mut workspace, "Read", &input)?;
        // Allow reads and writes, but deny the final rename over this file.
        const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(&path)?;
        let error = execute(&mut workspace, "Write", &input).unwrap_err();
        assert!(error.to_string().contains("EPERM"), "{error}");
        assert_eq!(fs::read_to_string(&path)?, "before");
        assert_eq!(workspace.snapshot(&path), Some("before"));
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        drop(reader);
        execute(&mut workspace, "Write", &input)?;
        assert_eq!(fs::read_to_string(&path)?, "after");
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn streamed_utf16_window_refuses_writers_before_decoding_the_tail() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("large.txt");
        // The surrogate pair straddles the decoder's 8192-byte boundary.
        let head = format!("\u{feff}{}\n\u{1f642}中\r\n", "x".repeat(4093));
        let mut file = fs::File::create(&path)?;
        file.write_all(&WorkspaceTextEncoding::Utf16Be.encode(&head))?;
        // An odd final byte makes a whole-file decode observably fail.
        file.set_len(FILE_LIMIT_BYTES + 1)?;
        drop(file);

        let mut workspace = Workspace::new(root.path(), &[])?;
        let window = execute(
            &mut workspace,
            "Read",
            &json!({"file_path": "large.txt", "offset": 2, "limit": 1}),
        )?;
        assert_eq!(window, "2\t\u{1f642}中");
        assert!(workspace.is_partial_view(&path));
        for (tool, input) in [
            ("Write", json!({"file_path": "large.txt", "content": "new"})),
            (
                "Edit",
                json!({"file_path": "large.txt", "old_string": "中", "new_string": "new"}),
            ),
        ] {
            let error = execute(&mut workspace, tool, &input).unwrap_err();
            assert_eq!(error.to_string(), NOT_READ_YET, "{tool}");
        }
        assert_eq!(fs::metadata(path)?.len(), FILE_LIMIT_BYTES + 1);
        Ok(())
    }

    #[test]
    fn write_preserves_bom_crlf_and_snapshot_for_followup_edit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("text.txt");
        for encoding in [
            WorkspaceTextEncoding::Utf8,
            WorkspaceTextEncoding::Utf16Le,
            WorkspaceTextEncoding::Utf16Be,
        ] {
            let mut workspace = Workspace::new(root.path(), &[])?;
            fs::write(&path, encoding.encode("\u{feff}old\r\n"))?;
            execute(&mut workspace, "Read", &json!({"file_path": "text.txt"}))?;
            execute(
                &mut workspace,
                "Write",
                &json!({"file_path": "text.txt", "content": "新\n\u{1f642}\r\n"}),
            )?;
            let expected = "\u{feff}新\r\n\u{1f642}\r\n";
            assert_eq!(fs::read(&path)?, encoding.encode(expected));
            assert_eq!(workspace.snapshot(&path), Some(expected));
            execute(
                &mut workspace,
                "Edit",
                &json!({"file_path": "text.txt", "old_string": "新", "new_string": "next"}),
            )?;
            let read = execute(&mut workspace, "Read", &json!({"file_path": "text.txt"}))?;
            assert!(read.starts_with("1\tnext\n2\t\u{1f642}\n3\t"));
        }
        Ok(())
    }

    #[test]
    fn edit_refills_bom_only_file_after_empty_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("text.txt");
        // Literal BOM + U+65B0 in UTF-8, UTF-16LE and UTF-16BE.
        for (bytes, bom_len) in [
            (b"\xef\xbb\xbf\xe6\x96\xb0".as_slice(), 3),
            (b"\xff\xfe\xb0\x65".as_slice(), 2),
            (b"\xfe\xff\x65\xb0".as_slice(), 2),
        ] {
            let mut workspace = Workspace::new(root.path(), &[])?;
            fs::write(&path, bytes)?;
            execute(&mut workspace, "Read", &json!({"file_path": "text.txt"}))?;
            for new in ["新", "\u{feff}新"] {
                execute(
                    &mut workspace,
                    "Write",
                    &json!({"file_path": "text.txt", "content": ""}),
                )?;
                assert_eq!(fs::read(&path)?, &bytes[..bom_len]);
                assert_eq!(workspace.snapshot(&path), Some("\u{feff}"));
                execute(
                    &mut workspace,
                    "Edit",
                    &json!({"file_path": "text.txt", "old_string": "", "new_string": new}),
                )?;
                assert_eq!(fs::read(&path)?, bytes);
                assert_eq!(workspace.snapshot(&path), Some("\u{feff}新"));
            }
        }
        Ok(())
    }

    #[test]
    fn crlf_write_and_edit_credit_only_actual_changes() -> Result<()> {
        use crate::commit_attribution as attribution;

        let root = tempfile::tempdir()?;
        let mut workspace = Workspace::new(root.path(), &[])?;
        let input = json!({"file_path": "crlf.txt"});
        let original = "a\r\nb\r\nc\r\n";
        fs::write(root.path().join("crlf.txt"), original)?;
        let path = workspace.resolve_file(&input)?;
        let attr_path = attribution::strip_verbatim(&path.to_string_lossy());
        let check = |expected: &str, contribution: i64| -> Result<()> {
            assert_eq!(fs::read(&path)?, expected.as_bytes());
            let tracker = attribution::tracker().expect("write installs the tracker");
            let key =
                attribution::normalize_file_path(&attr_path, &tracker.cwd, tracker.sep, &|_| None);
            let state = &tracker.state.file_states[&key];
            assert_eq!(state.claude_contribution, contribution);
            assert_eq!(
                state.content_hash,
                attribution::compute_content_hash(expected)
            );
            Ok(())
        };
        execute(&mut workspace, "Read", &input)?;
        execute(
            &mut workspace,
            "Write",
            &json!({"file_path": "crlf.txt", "content": "a\nb\nc\n"}),
        )?;
        check(original, 0)?;
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path": "crlf.txt", "old_string": "b", "new_string": "B"}),
        )?;
        check("a\r\nB\r\nc\r\n", 1)?;
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod workspace_read_hard_link_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ranged_image_pdf_and_pdf_extraction_refuse_external_hard_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let mut workspace = Workspace::new(root.path(), &[])?;
        let check_rejected = |error: anyhow::Error| {
            assert!(
                format!("{error:#}")
                    .contains("workspace reads refuse files with multiple NTFS hard links"),
                "unexpected refusal: {error:#}"
            );
        };

        let range_source = outside.path().join("range.txt");
        let range_alias = root.path().join("range.txt");
        fs::write(&range_source, vec![b'x'; FILE_LIMIT_BYTES as usize + 1])?;
        fs::hard_link(&range_source, &range_alias)?;
        let error = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"range.txt", "offset":1, "limit":1}),
        )
        .expect_err("oversized ranged text reads must refuse hard links");
        check_rejected(error);
        assert!(!workspace.has_snapshot(&range_alias));

        let image_source = outside.path().join("source.png");
        let image_alias = root.path().join("alias.png");
        fs::write(&image_source, b"CN_SYNTHETIC_OUTSIDE_IMAGE")?;
        fs::hard_link(&image_source, &image_alias)?;
        let image_path = workspace.resolve_file(&json!({"file_path":"alias.png"}))?;
        check_rejected(read_image_result(&image_path).unwrap_err());

        let pdf_source = outside.path().join("source.pdf");
        let pdf_alias = root.path().join("alias.pdf");
        fs::write(&pdf_source, b"%PDF-1.7\nCN_SYNTHETIC_OUTSIDE_PDF")?;
        fs::hard_link(&pdf_source, &pdf_alias)?;
        let pdf_path = workspace.resolve_file(&json!({"file_path":"alias.pdf"}))?;
        check_rejected(read_pdf_document(&pdf_path).unwrap_err());
        check_rejected(
            extract_pdf_pages_range(
                &pdf_path,
                Some(PdfPageRange {
                    first: 1,
                    last: Some(1),
                }),
                "unused-poppler",
                &|| false,
                Some(root.path()),
            )
            .unwrap_err(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod dangling_symlink_write_tests {
    use super::*;
    use serde_json::json;

    #[cfg(windows)]
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[cfg(unix)]
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[test]
    fn write_rejects_dangling_symlink_to_external_target() {
        let root = tempfile::tempdir().expect("create workspace root");
        let outside = tempfile::tempdir().expect("create outside root");
        let alias = root.path().join("alias.txt");
        let intermediate = root.path().join("intermediate.txt");
        let external = outside.path().join("new.txt");
        symlink_file(&external, &intermediate).expect("create inner dangling link");
        symlink_file(Path::new("intermediate.txt"), &alias)
            .expect("create outer relative dangling link");
        let mut workspace = Workspace::new(root.path(), &[]).expect("create workspace");

        let error = execute(
            &mut workspace,
            "Write",
            &json!({"file_path": "alias.txt", "content": "blocked"}),
        )
        .expect_err("Write must reject an external dangling link");
        assert!(error.to_string().contains("outside the workspace"));
        assert!(!external.exists());
    }

    #[test]
    fn write_follows_internal_dangling_symlink_without_replacing_alias() {
        let root = tempfile::tempdir().expect("create workspace root");
        let alias = root.path().join("alias.txt");
        let target = root.path().join("new.txt");
        symlink_file(Path::new("new.txt"), &alias).expect("create relative dangling link");
        let mut workspace = Workspace::new(root.path(), &[]).expect("create workspace");

        execute(
            &mut workspace,
            "Write",
            &json!({"file_path": "alias.txt", "content": "written"}),
        )
        .expect("Write should allow an internal dangling link");
        assert_eq!(fs::read_to_string(&target).expect("read target"), "written");
        assert!(
            fs::symlink_metadata(&alias)
                .expect("inspect alias")
                .file_type()
                .is_symlink()
        );
    }
}
