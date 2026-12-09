//! Read, Edit and Write: the UTF-8 file tools.
use super::shell_tools::run_bounded;
use super::workspace::{
    TextEncoding as WorkspaceTextEncoding, Workspace, file_mtime_ms, path_lock,
};
use crate::fs_operations::{TextEncoding, find_similar_file, write_file_sync_and_flush};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs,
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
pub const WRITE_DESCRIPTION: &str = r#"Writes a file to the local filesystem.

Usage:
- This tool will overwrite the existing file if there is one at the provided path.
- If this is an existing file, you MUST use the Read tool first to read the file's contents. This tool will fail if you did not read the file first.
- Prefer the Edit tool for modifying existing files — it only sends the diff. Only use this tool to create new files or for complete rewrites.
- NEVER create documentation files (*.md) or README files unless explicitly requested by the User.
- Only use emojis if the user explicitly requests it. Avoid writing emojis to files unless asked."#;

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
///   smallest old_string that's clearly unique— ). The capture ran with
///   `USER_TYPE` unset, which is this repository's own stated external-build
///   condition, so 1095 bytes is the non-ant text. An ant build would be longer.
/// * `isCompactLinePrefixEnabled()` chooses how the line-number prefix is
///   *named* in the second bullet: `"line number + tab"` when compact is on,
///   `"spaces + line number + arrow"` when off. Measured
///   `isCompactLinePrefixEnabled() === true` (`bun .tmp-r50l8-capture.ts`),
///   because the GrowthBook killswitch `tengu_compact_line_prefix_killswitch`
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
///   number prefix in the old_string"* — depends on Read actually emitting a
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
    r#"- When editing text from Read tool output, ensure you preserve the exact indentation (tabs/spaces) as it appears AFTER the line number prefix. The line number prefix format is: line number + tab. Everything after that is the actual file content to match. Never include any part of the line number prefix in the old_string or new_string.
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
/// prompt-shaping fields come from the GrowthBook override `tengu_amber_wren` and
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
/// tool_result for a deduped Read (`FileReadTool.ts:686-690`).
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
/// Legacy's mapper appends it to every `text` tool_result whose selected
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
/// unported GrowthBook tier.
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
        .map(|note| note.into_owned())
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
/// Legacy's image tool_result has no text in it, so [`IMAGE_BLOCK_SENT_NOTE`] is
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
    let file = crate::image_resizer::read_image_with_token_budget(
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
    let original_size = path
        .metadata()
        .with_context(|| format!("could not stat {}", path.display()))?
        .len();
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
        .map(|output| output.status.success() || !output.stderr.is_empty())
        .unwrap_or(false);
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
    command.arg(path).arg(&prefix);
    let cancel = || cancelled();
    let output = run_bounded(command, &cancel, PDF_EXTRACT_TIMEOUT)?;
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
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jpg"))
        .collect();
    pages.sort();
    if pages.is_empty() {
        bail!("pdftoppm produced no output pages. The PDF may be invalid.");
    }
    Ok(PdfExtraction {
        count: pages.len(),
        output_dir,
        pages,
        original_size,
    })
}

/// The tool result FileReadTool maps for a `parts` result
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
        let buffer =
            fs::read(page).with_context(|| format!("could not read {}", page.display()))?;
        let (data, media_type) = page_image_bytes(&buffer)?;
        blocks.push(crate::api::ContentBlock::Image(format!(
            "data:image/{media_type};base64,{}",
            crate::image_resizer::encode_base64(&data)
        )));
    }
    Ok(blocks)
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
/// hand back both legacy halves — the `parts` tool_result text and the page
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

/// `readPDF` (`src/utils/pdf.ts:34-105`) plus legacy's `case 'pdf'` halves.
///
/// Returns `(text, block)`: the text is
/// `PDF file read: <path> (<size>)` (`FileReadTool.ts:672-678`), which is the
/// WHOLE tool result, and the block is the one `document` block legacy sends as
/// a SEPARATE `isMeta` user message (`:999-1016`) — never part of the
/// tool_result content.
///
/// The error strings are `readPDF`'s, with the RESOLVED path (legacy's
/// `resolvedFilePath`) run through [`crate::commit_attribution::strip_verbatim`]
/// for the same `\\?\` reason [`read_image_result`] does it.
pub(crate) fn read_pdf_document(path: &Path) -> Result<(String, crate::api::ContentBlock)> {
    use base64::Engine;
    let display_path = crate::commit_attribution::strip_verbatim(&path.display().to_string());
    let original_size = fs::metadata(path)
        .with_context(|| format!("PDF file is empty: {display_path}"))?
        .len();
    if original_size == 0 {
        bail!("PDF file is empty: {display_path}");
    }
    if original_size > PDF_TARGET_RAW_SIZE {
        bail!(
            "PDF file exceeds maximum allowed size of {}.",
            format_file_size(PDF_TARGET_RAW_SIZE)
        );
    }
    let bytes = fs::read(path)?;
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
/// GrowthBook killswitch defaults false) and the branch [`EDIT_DESCRIPTION`]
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
            .map_err(|error| Error::new(ErrorKind::Other, error.to_string()))?;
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

/// `MAX_EDIT_FILE_SIZE` (`FileEditTool.ts:84`), a 1 GiB stat-byte guard against
/// OOM — not Read's 1 MiB text cap.
const MAX_EDIT_FILE_SIZE: u64 = 1024 * 1024 * 1024;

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

/// What `readFileSyncWithMetadata` hands a writer: the CRLF-normalised text, the
/// encoding it detected, and the line endings it sampled from the raw head
/// (`src/utils/fileRead.ts:75-98`).
pub(crate) struct EditableFile {
    pub content: String,
    pub encoding: FileEncoding,
    pub endings: LineEndings,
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
/// then normalise CRLF to LF for matching.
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
    let bytes = fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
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
        content: normalize_line_endings(&text),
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
/// `existing` is the CRLF-normalised current text, or `None` when the file does
/// not exist — the two cases legacy distinguishes before anything else.
fn edit_file(
    workspace: &Workspace,
    path: &Path,
    file_path: &str,
    input: &Value,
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
    let existing = if path.exists() {
        Some(read_editable_file(path)?)
    } else {
        None
    };
    let Some(existing) = existing.as_ref() else {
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
            message.push_str(&format!(" Did you mean {similar}?"));
        }
        bail!("{message}");
    };
    let normalized = existing.content.as_str();
    // `:249-264` — an empty `old_string` against an existing file is file
    // CREATION, so it may only fill a file whose content is blank.
    if old.is_empty() {
        if !normalized.trim().is_empty() {
            bail!("Cannot create new file - file already exists.");
        }
        return Ok((new.to_owned(), edit_success_message(file_path, replace_all)));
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
/// `blocks_out` is set to `Some(..)` by the one arm whose legacy tool_result is
/// an ARRAY rather than a string: the image `Read` arm (`FileReadTool.ts:656-668`).
/// Both PDF arms leave it untouched, because legacy's PDF tool_result is the
/// `pdf` / `parts` summary STRING (`:672-685`) and their blocks travel in
/// `newMessages` instead: `meta_out` receives the text note from the image arm
/// (`:879-890`), the page-image array from `.pdf` + `pages` (`:916-945`) and the
/// one `document` block from a whole-document read (`:999-1016`). The notebook
/// `Read` arm also sets `blocks_out`: its legacy tool_result `content` is the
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
            // `validateInput` parses and bounds `pages` on every Read, before
            // the extension is considered (`FileReadTool.ts:418-440`).
            let pages = Workspace::optional_str(input, "pages")?
                .map(validate_pdf_pages)
                .transpose()?;
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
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
                    if metadata.is_file() && metadata.len() > MAX_EDIT_FILE_SIZE {
                        bail!(
                            "File is too large to edit ({}). Maximum editable file size is {}.",
                            format_file_size(metadata.len()),
                            format_file_size(MAX_EDIT_FILE_SIZE)
                        );
                    }
                }
            }
            let existing = if path.exists() {
                Some(read_editable_file(&path)?)
            } else {
                None
            };
            let existing_text = existing.as_ref().map(|file| file.content.as_str());
            let encoding = existing
                .as_ref()
                .map(|file| file.encoding)
                .unwrap_or(FileEncoding::Utf8);
            let (new_content, message) = if name == "Edit" {
                edit_file(workspace, &path, &file_path, input)?
            } else {
                let content = Workspace::input_str(input, "content")?.to_owned();
                match existing_text {
                    // `FileWriteTool.ts:198-219` — the same read gate, with the
                    // Write tool's own staleness sentence.
                    Some(raw) => {
                        require_fresh_read(workspace, &path, Some(raw), "Write")?;
                        // Re-apply the file's existing line-ending convention.
                        // `Write` used to store the model's `content` verbatim,
                        // so writing LF text to a CRLF file converted the whole
                        // file to LF — an unrequested whitespace churn across
                        // every line. `Edit` already re-applies `existing.endings`
                        // (`:1747`), and `fs_operations::write_text_content`
                        // documents re-expansion as the write path's job. A file
                        // that was CRLF stays CRLF; the result is what a human
                        // editor's save would produce.
                        let endings = detect_line_endings(raw);
                        let content = apply_line_endings(&content, endings);
                        (
                            content,
                            format!("The file {file_path} has been updated successfully."),
                        )
                    }
                    // A brand-new file has no convention to preserve, so the
                    // model's `content` is written as given.
                    None => (
                        content,
                        format!("File created successfully at: {file_path}"),
                    ),
                }
            };
            // Re-read under the path lock immediately before writing. This
            // closes the stale-snapshot window between validation and write for
            // all executors in this process.
            verify_still_fresh(workspace, &path, name)?;
            write_editable_file(&path, &new_content, encoding)?;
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
                        &old_file.content,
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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_pdf_and_mitigation_gates_match_the_legacy_predicates() {
        let catalog = crate::model_catalog::ModelCatalog::builtin();
        let check = |id: &str| {
            assert_eq!(
                is_pdf_supported(id),
                legacy_is_pdf_supported(id),
                "pdf {id}"
            );
            let lowered = id.to_ascii_lowercase();
            let base = lowered.split('[').next().unwrap_or_default();
            assert_eq!(
                file_read_mitigation_included(Some(id)),
                legacy_file_read_mitigation_included(base),
                "mitigation {id}"
            );
        };
        for (id, _) in catalog.test_known_pairs() {
            check(id);
        }
        for id in [
            "my-opus-4-6-clone",
            "opus-4-6",
            "claude-opus-4-6-preview",
            "CLAUDE-OPUS-4-6-20260101",
            "us.anthropic.claude-opus-4-6-v1",
            "bedrock:anthropic.claude-3-haiku-20240307-v1:0",
            "",
            "gpt-4o",
        ] {
            check(id);
        }
    }

    #[test]
    fn successful_text_read_enqueues_only_at_the_read_handler_success_boundary() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        fs::write(&path, "first\nsecond\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        workspace.record_read(path.clone(), "first\nsecond\n".into());
        assert!(workspace.drain_instruction_read_targets().is_empty());
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            // Numbered, per [`render_read_output`]: a trailing newline yields the
            // final empty numbered line, which is legacy's measured behaviour.
            expected_read("1\tfirst\n2\tsecond\n3\t")
        );
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":2,"limit":1})
            )
            .unwrap(),
            expected_read("2\tsecond")
        );
        let targets = workspace.drain_instruction_read_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].canonicalize().unwrap(),
            path.canonicalize().unwrap()
        );
        assert!(workspace.drain_instruction_read_targets().is_empty());
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"a.txt","old_string":"first","new_string":"updated"}),
        )
        .unwrap();
        assert!(workspace.drain_instruction_read_targets().is_empty());
        execute(
            &mut workspace,
            "Write",
            &json!({"file_path":"created.txt","content":"created"}),
        )
        .unwrap();
        assert!(workspace.drain_instruction_read_targets().is_empty());
    }

    #[test]
    fn read_range_strips_a_bom_and_crlf_and_counts_lines_through_the_tool() {
        let root = tempfile::tempdir().unwrap();
        // A UTF-8 BOM and CRLF line endings are exactly the pair the legacy
        // fast path normalises (`readFileInRange.ts:138,151-155`); `read_utf8`
        // keeps the BOM, so the delegation is what removes it from the wire.
        fs::write(root.path().join("bom.txt"), "\u{feff}one\r\ntwo\r\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"bom.txt"})).unwrap(),
            expected_read("1\tone\n2\ttwo\n3\t")
        );
        // Beyond EOF the warning's total comes from the same range read: BOM
        // stripped, trailing newline counted, so three lines — not the two a
        // `str::lines()` port would report.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"bom.txt","offset":9,"limit":2})
            )
            .unwrap(),
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (9). The file has 3 lines.</system-reminder>"
        );
    }

    #[test]
    fn read_refuses_a_whole_file_over_the_cap_with_the_file_too_large_sentence() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("big.txt"),
            vec![b'a'; (FILE_LIMIT_BYTES + 1) as usize],
        )
        .unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let error = execute(&mut workspace, "Read", &json!({"file_path":"big.txt"}))
            .expect_err("the whole-file read is over the 1 MiB cap");
        // `FileTooLargeError`'s exact string (`readFileInRange.ts:57-67`), not
        // `read_utf8`'s generic "requires a file of at most 1 MiB".
        assert_eq!(
            error.to_string(),
            "File content (1MB) exceeds maximum allowed size (1MB). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
        );
    }

    #[test]
    fn a_ranged_read_serves_a_file_over_the_whole_file_cap() {
        // The whole-file sentence tells the model to "Use offset and limit
        // parameters". That remedy must actually work: a >1 MiB file read with
        // `offset`+`limit` used to fail with the very same `read_utf8` ceiling,
        // because the ranged branch still called `read_utf8(FILE_LIMIT_BYTES)`.
        let root = tempfile::tempdir().unwrap();
        // Six bytes per line (`000000\n`) pads the file past 1 MiB while
        // keeping the line index equal to the line number.
        let mut body = String::new();
        for line in 0..(FILE_LIMIT_BYTES as usize / 6 + 10) {
            body.push_str(&format!("{line:06}\n"));
        }
        assert!(body.len() as u64 > FILE_LIMIT_BYTES);
        fs::write(root.path().join("huge.log"), &body).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"huge.log","offset":3,"limit":2}),
        )
        .expect("a ranged read of an oversized file must succeed");
        // A trailing file-read-mitigation reminder may follow; only the
        // served window is this test's concern.
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines[0], "3\t000002", "{output}");
        assert_eq!(lines[1], "4\t000003", "{output}");
        assert!(!output.contains("000001\n"), "the window starts at line 3");
    }

    #[test]
    fn a_ranged_read_serves_the_first_line_whole_after_the_bom_probe() {
        // The oversized reader peeks two bytes to detect UTF-16. That probe used
        // to consume them from the stream, so the FIRST served line lost its
        // first two characters while every later line re-aligned on a newline
        // (which is why reading from `offset: 3` never exposed the bug).
        let root = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for line in 0..(FILE_LIMIT_BYTES as usize / 6 + 10) {
            body.push_str(&format!("{line:06}\n"));
        }
        assert!(body.len() as u64 > FILE_LIMIT_BYTES);
        fs::write(root.path().join("huge.log"), &body).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"huge.log","offset":1,"limit":1}),
        )
        .expect("a ranged read of an oversized file must succeed");
        assert_eq!(
            output.lines().next(),
            Some("1\t000000"),
            "the first line must not lose its head: {output}"
        );
    }

    #[test]
    fn ranged_stream_keeps_a_bounded_prefix_of_an_oversized_line_without_newline() {
        let input = vec![b'a'; MAX_RANGED_READ_BYTES as usize + 16];
        let mut reader = std::io::Cursor::new(input);
        let output = stream_utf8_range(
            &mut reader,
            Some(1),
            Some(1),
            MAX_RANGED_READ_BYTES,
            &|| false,
        )
        .unwrap();

        assert!(output.starts_with("1\t"));
        assert!(output[2..].starts_with("aaaaaaaaaaaaaaaa"));
        assert!(output.ends_with(RANGED_READ_TRUNCATION_MARKER));
        assert_eq!(
            output.len(),
            MAX_RANGED_READ_BYTES as usize + RANGED_READ_TRUNCATION_MARKER.len()
        );
        assert!(!output.contains("fewer than 1 lines"));
    }

    #[test]
    fn ranged_stream_many_empty_lines_stays_within_the_byte_budget() {
        let budget = 256 * 1024;
        let mut reader = std::io::Cursor::new(vec![b'\n'; 200_000]);
        let output =
            stream_utf8_range(&mut reader, Some(1), Some(200_001), budget, &|| false).unwrap();

        assert!(output.starts_with("1\t\n2\t"));
        assert!(output.ends_with(RANGED_READ_TRUNCATION_MARKER));
        assert!(output.len() <= budget as usize + RANGED_READ_TRUNCATION_MARKER.len());
        let body = output
            .strip_suffix(RANGED_READ_TRUNCATION_MARKER)
            .expect("the output must carry the truncation marker");
        let lines = body.split('\n').collect::<Vec<_>>();
        assert!(
            lines.len() > 100,
            "the test should exercise many short lines"
        );
        assert!(lines.len() < 200_001, "the byte budget must stop the range");
        for (index, line) in lines.iter().enumerate() {
            assert_eq!(*line, format!("{}\t", index + 1));
        }
    }

    #[test]
    fn oversized_single_line_read_stays_within_the_configured_token_limit() {
        let _environment =
            crate::env_guard::EnvGuard::set("CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS", "25000");
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("minified.txt");
        fs::write(&path, vec![b'a'; MAX_RANGED_READ_BYTES as usize + 16]).unwrap();

        let output = read_oversized_range(&path, Some(1), Some(1), "txt", &|| false).unwrap();

        assert!(output.starts_with("1\t"), "{output}");
        assert!(output.ends_with(RANGED_READ_TRUNCATION_MARKER), "{output}");
        assert!(
            crate::attachments::rough_token_count_for_file_type(&output, "txt")
                <= DEFAULT_MAX_OUTPUT_TOKENS,
            "the visible partial line must stay under the configured token limit"
        );
    }

    #[test]
    fn ranged_stream_preserves_first_line_bom_crlf_and_utf8_safe_truncation() {
        let mut reader = std::io::Cursor::new("\u{feff}first\r\nsecond".as_bytes());
        assert_eq!(
            stream_utf8_range(&mut reader, Some(1), Some(1), 32, &|| false).unwrap(),
            "1\tfirst"
        );

        let mut reader = std::io::Cursor::new("x€tail".as_bytes());
        let output = stream_utf8_range(&mut reader, Some(1), Some(1), 5, &|| false).unwrap();
        assert!(output.starts_with("1\tx"), "{output}");
        assert!(output.ends_with(RANGED_READ_TRUNCATION_MARKER), "{output}");
        assert!(
            !output.contains('�'),
            "truncation must not split a UTF-8 character"
        );
    }

    #[test]
    fn ranged_stream_keeps_the_final_empty_line_after_a_trailing_newline() {
        let mut reader = std::io::Cursor::new(b"first\n");
        assert_eq!(
            stream_utf8_range(&mut reader, Some(1), Some(2), 64, &|| false).unwrap(),
            "1\tfirst\n2\t"
        );

        let mut reader = std::io::Cursor::new(b"first\n");
        assert_eq!(
            stream_utf8_range(&mut reader, Some(2), Some(1), 64, &|| false).unwrap(),
            "2\t"
        );
    }

    #[test]
    fn ranged_stream_removes_only_one_carriage_return_before_a_line_feed() {
        let mut reader = std::io::Cursor::new(b"first\r\r\nsecond");
        assert_eq!(
            stream_utf8_range(&mut reader, Some(1), Some(2), 64, &|| false).unwrap(),
            "1\tfirst\r\n2\tsecond"
        );
    }

    #[test]
    fn oversized_utf16_ranges_decode_incrementally_and_preserve_line_semantics() {
        let text = format!(
            "\u{feff}first\r\nsecond\r\n{}",
            "discarded\n".repeat(20_000)
        );
        let bytes = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let total_bytes = bytes.len() as u64;
        let mut reader = std::io::Cursor::new(bytes);
        let mut decoded = std::io::BufReader::new(Utf16ToUtf8Reader::new(&mut reader, true));
        let output = stream_utf8_range(&mut decoded, Some(1), Some(2), 128, &|| false).unwrap();
        drop(decoded);

        assert_eq!(output, "1\tfirst\n2\tsecond");
        assert!(
            reader.position() < total_bytes / 10,
            "a short range must not decode the whole UTF-16 file"
        );
    }

    #[test]
    fn utf16_stream_decoder_rejects_odd_bytes_and_unpaired_surrogates() {
        let mut odd = std::io::Cursor::new(vec![0x41]);
        let mut decoder = Utf16ToUtf8Reader::new(&mut odd, true);
        let mut output = String::new();
        assert!(std::io::Read::read_to_string(&mut decoder, &mut output).is_err());

        let mut unpaired = std::io::Cursor::new(vec![0x00, 0xD8]);
        let mut decoder = Utf16ToUtf8Reader::new(&mut unpaired, true);
        let mut output = String::new();
        assert!(std::io::Read::read_to_string(&mut decoder, &mut output).is_err());
    }

    #[test]
    fn utf16_stream_decoder_keeps_surrogate_pairs_across_chunk_boundaries() {
        let text = format!("{}🌍tail", "a".repeat(4095));
        let little_endian = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut decoder = Utf16ToUtf8Reader::new(std::io::Cursor::new(little_endian), true);
        let mut output = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut output).unwrap();
        assert_eq!(output, text);

        let big_endian = text
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>();
        let mut decoder = Utf16ToUtf8Reader::new(std::io::Cursor::new(big_endian), false);
        let mut output = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut output).unwrap();
        assert_eq!(output, text);
    }

    #[test]
    fn a_ranged_read_strips_the_utf8_bom_the_whole_file_reader_strips() {
        // `read_file_in_range_from_str` drops a leading U+FEFF; the byte-level
        // oversized path must agree or the same file's first line would be
        // numbered differently depending on which reader served it.
        let root = tempfile::tempdir().unwrap();
        let mut body = String::from("\u{feff}first-line\n");
        for line in 0..(FILE_LIMIT_BYTES as usize / 6 + 10) {
            body.push_str(&format!("{line:06}\n"));
        }
        assert!(body.len() as u64 > FILE_LIMIT_BYTES);
        fs::write(root.path().join("bom.log"), &body).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"bom.log","offset":1,"limit":1}),
        )
        .expect("a ranged read of a BOM-prefixed oversized file must succeed");
        assert_eq!(output.lines().next(), Some("1\tfirst-line"), "{output}");
    }

    #[test]
    fn a_numeric_string_limit_is_coerced_like_offset() {
        // legacy's `semanticNumber` coerces a numeric string for both fields;
        // `positive_usize` (number-only) rejected `limit: "2"`.
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"a.txt","limit":"2"}),
        )
        .expect("a numeric-string limit parses");
        assert!(output.starts_with("1\tone\n2\ttwo"), "{output}");
        let zero = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"a.txt","limit":"0"}),
        )
        .expect_err("limit 0 stays invalid");
        assert_eq!(zero.to_string(), "limit must be a positive integer");
    }

    #[test]
    fn transformed_instruction_partial_view_cannot_authorize_edit_or_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        let raw = "---\npaths: src/**\n---\nbody\n";
        fs::write(&path, raw).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        workspace.record_instruction_attachment(path.clone(), raw.into(), true);
        for (name, input) in [
            (
                "Edit",
                json!({"file_path":"CLAUDE.md","old_string":"body","new_string":"changed"}),
            ),
            (
                "Write",
                json!({"file_path":"CLAUDE.md","content":"changed"}),
            ),
        ] {
            assert_eq!(
                execute(&mut workspace, name, &input)
                    .unwrap_err()
                    .to_string(),
                "File has not been read yet. Read it first before writing to it."
            );
            assert!(workspace.is_partial_view(&path));
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            assert!(workspace.drain_instruction_read_targets().is_empty());
        }
        execute(&mut workspace, "Read", &json!({"file_path":"CLAUDE.md"})).unwrap();
        assert!(!workspace.is_partial_view(&path));
        assert_eq!(workspace.snapshot(&path), Some(raw));
        assert_eq!(workspace.drain_instruction_read_targets().len(), 1);
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"CLAUDE.md","old_string":"body","new_string":"changed"}),
        )
        .unwrap();
        assert!(workspace.drain_instruction_read_targets().is_empty());
        assert!(fs::read_to_string(&path).unwrap().contains("changed"));
    }

    #[test]
    fn explicit_ranged_read_clears_injected_partial_flag_like_the_source() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        let raw = "first\nbody\n";
        fs::write(&path, raw).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        workspace.record_instruction_attachment(path.clone(), raw.into(), true);
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"CLAUDE.md","offset":2,"limit":1})
            )
            .unwrap(),
            expected_read("2\tbody")
        );
        assert!(!workspace.is_partial_view(&path));
        // The SNAPSHOT stays raw even though the result is numbered — legacy
        // stores `content` in `readFileState` before its mapper adds the prefix
        // (`FileReadTool.ts:1030-1035` vs `:698`), which is what lets `old_string`
        // be plain file text. Asserted here because it is the half of the
        // numbering change that keeps Edit working.
        assert_eq!(workspace.snapshot(&path), Some(raw));
        assert_eq!(workspace.drain_instruction_read_targets().len(), 1);
        execute(
            &mut workspace,
            "Write",
            &json!({"file_path":"CLAUDE.md","content":"updated"}),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "updated");
        assert!(workspace.drain_instruction_read_targets().is_empty());
    }

    #[test]
    fn invalid_or_failed_read_does_not_upgrade_partial_state_or_enqueue() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        fs::write(&path, "body").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        workspace.record_instruction_attachment(path.clone(), "body".into(), true);
        for input in [
            // `limit` is `int().positive()` (`FileReadTool.ts:233`) so 0 stays
            // invalid here, but `offset:0` was REMOVED from this list: legacy's
            // `offset` is `int().nonnegative()` (`:230`) and
            // `.tmp-r50l1-parse.ts` measures `offset=0 parses=true`, which
            // disproves what this case used to assert. `offset:-1` is the
            // measured-negative replacement (`offset=-1 parses=false`).
            json!({"file_path":"a.txt","offset":-1}),
            json!({"file_path":"a.txt","limit":0}),
            json!({"file_path":"a.txt","limit":"invalid"}),
            json!({"file_path":"missing.txt"}),
            json!({"file_path":"../outside.txt"}),
        ] {
            assert!(execute(&mut workspace, "Read", &input).is_err());
            assert!(workspace.is_partial_view(&path));
            assert!(workspace.drain_instruction_read_targets().is_empty());
        }
        fs::write(&path, [0xff, 0xff]).unwrap();
        assert!(execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).is_err());
        assert!(workspace.is_partial_view(&path));
        assert_eq!(workspace.snapshot(&path), Some("body"));
        assert!(workspace.drain_instruction_read_targets().is_empty());
    }

    /// `offset: 0` is a *legal* Read in legacy, not an error:
    /// `FileReadTool.ts:230` is `z.number().int().nonnegative()` and
    /// `FileReadTool.ts:1020` special-cases it
    /// (`const lineOffset = offset === 0 ? 0 : offset - 1`). Measured with
    /// `.tmp-r50l1-parse.ts` against the real zod schema:
    /// `Read.offset=0 parses=true`, `Read.offset=-1 parses=false`,
    /// `Read.limit=0 parses=false`. Rust previously routed both fields through
    /// `positive_usize`, which rejected the legal `offset: 0`.
    #[test]
    fn read_offset_zero_is_accepted_and_reads_from_the_first_line() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":0})
            )
            .unwrap(),
            // Measured (`_read-semantics.json` → `offsetZero`): legacy selects
            // the same LINES as `offset: 1` but stamps them from the raw
            // parameter, so the text differs — `startLine: offset` is passed
            // through verbatim at `FileReadTool.ts:1052`.
            expected_read("0\tone\n1\ttwo\n2\tthree\n3\t")
        );
        // Same LINES as `offset: 0`, differing only in the numbering base, and
        // both differ from `offset: 2`.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1})
            )
            .unwrap(),
            expected_read("1\tone\n2\ttwo\n3\tthree\n4\t")
        );
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":2})
            )
            .unwrap(),
            expected_read("2\ttwo\n3\tthree\n4\t")
        );
        // `limit` keeps its own, stricter rule: positive, so 0 is still refused.
        assert!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","limit":0})
            )
            .is_err()
        );
        // A numeric *string* is accepted by both, via legacy's `semanticNumber`
        // wrapper — measured `Read.offset="3" parses=true`.
        //
        // **How legacy handles it, and why parity here is exact.**
        // `semanticNumber` (`src/utils/semanticNumber.ts:29-35`) is a
        // `z.preprocess` that converts a `/^-?\d+(\.\d+)?$/` string with `Number`
        // BEFORE the inner `z.number()` sees it, so the tool body only ever
        // receives a number and the prefix arithmetic is numeric. Measured through
        // the tool's own `inputSchema.parse`
        // (`.tmp-vim-probe/r50-l8/_typeof2.json`): `offset:"3"` →
        // `parsedOffset: 3`, `startLineType: "number"`, wire
        // `"3\tthree\n4\t"` — byte-identical to Rust, which coerces then adds
        // (`render_read_output`'s `Workspace::non_negative_usize` path).
        //
        // This sentence is a correction of an earlier one this test carried. The
        // first probe called `FileReadTool.call({offset:"3"})` DIRECTLY, skipping
        // the schema, and observed `"03\tthree\n13\t"` — which is a real JS
        // string-concatenation (`0 + "3"`), but is NOT reachable through the wire
        // path. Do not "fix" this port to reproduce it: `03`/`13` would be
        // labelling lines by a coercion legacy undoes before it numbers them. The
        // lesson for every differential probe in this migration is on the file —
        // parse with the tool's schema, or the observation is of your own bypass.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":"3"})
            )
            .unwrap(),
            expected_read("3\tthree\n4\t")
        );
        assert!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1.5})
            )
            .is_err(),
            "`int()` still refuses a fraction (measured parses=false)"
        );
    }

    #[test]
    fn cancelled_read_keeps_partial_state_and_prior_successful_batch_targets() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first.txt");
        let cancelled_path = root.path().join("cancelled.txt");
        fs::write(&first, "first").unwrap();
        fs::write(&cancelled_path, "cancelled").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        execute(&mut workspace, "Read", &json!({"file_path":"first.txt"})).unwrap();
        workspace.record_instruction_attachment(cancelled_path.clone(), "cancelled".into(), true);
        assert!(
            execute_with_cancel(
                &mut workspace,
                "Read",
                &json!({"file_path":"cancelled.txt"}),
                &|| true
            )
            .is_err()
        );
        let checkpoints = std::cell::Cell::new(0);
        let cancelled = || {
            checkpoints.set(checkpoints.get() + 1);
            checkpoints.get() >= 3
        };
        assert_eq!(
            execute_with_cancel(
                &mut workspace,
                "Read",
                &json!({"file_path":"cancelled.txt"}),
                &cancelled
            )
            .unwrap_err()
            .to_string(),
            "tool execution cancelled"
        );
        assert!(workspace.is_partial_view(&cancelled_path));
        let targets = workspace.drain_instruction_read_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].canonicalize().unwrap(),
            first.canonicalize().unwrap()
        );
    }

    /// The `readFileState` / `nestedMemoryAttachmentTriggers` half of this test
    /// is unchanged: it still pins that a media read invents no text snapshot.
    ///
    /// The CONTENT expectation changed, and here is the disproof of the old one.
    /// This test used to assert that a `.png` whose bytes happen to be valid
    /// UTF-8 came back as numbered text. That was never legacy's behaviour — it
    /// was the artefact of the missing image arm, which let any UTF-8-decoding
    /// file fall through to `read_utf8`. Legacy dispatches on the EXTENSION
    /// (`FileReadTool.ts:866`, `if (IMAGE_EXTENSIONS.has(ext))`) before it reads
    /// anything, so a `.png` holding text is an image with text bytes in it.
    /// Measured against the real function under bun:
    ///
    /// ```text
    /// $ bun -e 'readImageWithTokenBudget("<21 bytes: native UTF-8 fallback>.png")'
    /// {type:"image", media:"image/png", size:21, dims:null,
    ///  b64:"bmF0aXZlIFVURi04IGZhbGxiYWNr"}
    /// ```
    ///
    /// i.e. `image/png` by magic-byte DEFAULT (`detectImageFormatFromBuffer`
    /// falls through to png for an unrecognised signature), and the raw bytes
    /// base64'd — `bmF0aXZl…` decodes to exactly "native UTF-8 fallback". No
    /// line numbers anywhere, because there is no text arm.
    ///
    /// `.pdf` is now refused rather than numbered, for the same reason: without
    /// `pages` the read goes to [`read_pdf_document`] (`FileReadTool.ts:987-1016`),
    /// which rejects text bytes at `readPDF`'s `%PDF-` header check
    /// (`pdf.ts:70-85`). Which of legacy's two sentences comes back depends on
    /// the model gate, so this matches either instead of pinning the
    /// environment.
    #[test]
    fn utf8_media_fallback_does_not_invent_supported_media_read_state_or_triggers() {
        let root = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        for extension in ["pdf", "png", "jpg", "jpeg", "gif", "webp"] {
            let name = format!("fake.{extension}");
            let path = root.path().join(&name);
            fs::write(&path, "native UTF-8 fallback").unwrap();
            let read = execute(&mut workspace, "Read", &json!({"file_path": name}));
            if extension == "pdf" {
                let error = read.unwrap_err().to_string();
                assert!(
                    error.starts_with("File is not a valid PDF (missing %PDF- header): ")
                        || error.starts_with("Reading full PDFs is not supported with this model."),
                    ".pdf must be refused, not numbered as text: {error}"
                );
            } else {
                assert_eq!(
                    read.unwrap(),
                    IMAGE_BLOCK_SENT_NOTE,
                    ".{extension} must take the IMAGE path, not the text path"
                );
            }
            assert!(!workspace.has_snapshot(&path));
            assert!(workspace.drain_instruction_read_targets().is_empty());
        }
    }

    #[test]
    fn read_range_and_replace_all_keep_snapshot() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\ntwo\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let ranged = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"a.txt", "offset":2, "limit":1}),
        )
        .unwrap();
        assert_eq!(ranged, expected_read("2\ttwo"));
        // The numbered result is what the model sees; the SNAPSHOT the Edit is
        // matched against is still raw file text, so `old_string: "two"` works
        // without the prefix. That asymmetry is legacy's (`readFileState` holds
        // `content`, the mapper adds the prefix) and this is the case that pins
        // it end-to-end.
        let path = root.path().join("a.txt");
        assert_eq!(workspace.snapshot(&path), Some("one\ntwo\ntwo\n"));
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"a.txt", "old_string":"two", "new_string":"TWO", "replace_all":true}),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "one\nTWO\nTWO\n"
        );
    }

    #[test]
    fn edit_requires_a_prior_read_and_a_fresh_snapshot() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "hello").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let edit = json!({"file_path":"a.txt","old_string":"hello","new_string":"world"});
        assert!(execute(&mut workspace, "Edit", &edit).is_err());
        execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        fs::write(root.path().join("a.txt"), "changed externally").unwrap();
        assert!(execute(&mut workspace, "Edit", &edit).is_err());
        execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"a.txt","old_string":"changed externally","new_string":"world"}),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "world"
        );
    }

    /// The lazy half of the pipeline end to end through the real loader: a
    /// successful `Read` queues its target, the batch driver discovers the
    /// conditional rule matching it, the injected file becomes a *partial view*
    /// that cannot authorise an `Edit` (while a real `Read` of it does), and the
    /// next batch re-injects nothing.
    ///
    /// This is the seam the whole feature was missing: `load_lazy_instructions`
    /// and the read-target queue both existed and both worked, but no
    /// production caller joined them, so `InstructionAttachment` had no
    /// producer and a `Read` never loaded a rule.
    #[test]
    fn read_batch_loads_matching_rule_and_injection_cannot_authorize_edit() {
        use crate::config::SettingsPaths;
        use crate::instruction_context::{LazySettings, load_workspace_batch};
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(project.join("src/deep")).unwrap();
        fs::create_dir_all(project.join(".claude/rules")).unwrap();
        fs::write(project.join("src/deep/a.rs"), "target-body\n").unwrap();
        let rule = project.join(".claude/rules/scoped.md");
        fs::write(&rule, "---\npaths: src/**\n---\nscoped-rule-marker").unwrap();
        let mut workspace = Workspace::new(&project, &[]).unwrap();
        // `Workspace::new` canonicalises and `Read` queues canonical paths, so
        // the session cwd handed to the loader has to be the canonical root too.
        // Windows short names make this observable: a `C:\Users\ADMINI~1\...`
        // cwd does not prefix-match a `C:\Users\Administrator\...` target, and
        // the loader's working-directory gate then rejects every Read.
        let paths = SettingsPaths::from_parts(
            root.path().join("codeness"),
            root.path().join("legacy"),
            workspace.root(),
            root.path().join("managed"),
        );
        let settings = LazySettings::resolve(&paths, &[], false)
            .unwrap()
            .expect("a plain session resolves lazy settings");
        execute(
            &mut workspace,
            "Read",
            &json!({"file_path": "src/deep/a.rs"}),
        )
        .unwrap();
        let batch = load_workspace_batch(Some(&settings), &mut workspace, &|| false)
            .unwrap()
            .expect("the matching rule is injected");
        let blocks = batch.blocks();
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        let crate::api::ContentBlock::InstructionAttachment { path, content } = &blocks[0] else {
            panic!("a typed attachment, not a pre-rendered reminder")
        };
        assert_eq!(content, "scoped-rule-marker");
        assert_eq!(
            std::path::Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            "scoped.md"
        );
        assert_eq!(batch.loaded[0].file_path.file_name().unwrap(), "scoped.md");
        // Injected is not read: the raw bytes are cached behind a partial view,
        // so the model sees the rule but still cannot Edit it.
        assert!(workspace.is_partial_view(&rule));
        let edit = json!({"file_path": ".claude/rules/scoped.md",
            "old_string": "scoped-rule-marker", "new_string": "edited-marker"});
        let denied = execute(&mut workspace, "Edit", &edit)
            .unwrap_err()
            .to_string();
        assert!(
            denied.contains("File has not been read yet. Read it first before writing to it."),
            "{denied}"
        );
        // A real Read of the file authorises the same Edit.
        execute(
            &mut workspace,
            "Read",
            &json!({"file_path": ".claude/rules/scoped.md"}),
        )
        .unwrap();
        execute(&mut workspace, "Edit", &edit).unwrap();
        assert_eq!(
            fs::read_to_string(&rule).unwrap(),
            "---\npaths: src/**\n---\nedited-marker"
        );
        // Nothing new was read, and the rule is already loaded, so a later
        // batch is empty rather than a second copy of the same reminder.
        assert!(
            load_workspace_batch(Some(&settings), &mut workspace, &|| false)
                .unwrap()
                .is_none()
        );
        // A session that suppresses instructions never injects.
        execute(
            &mut workspace,
            "Read",
            &json!({"file_path": "src/deep/a.rs"}),
        )
        .unwrap();
        assert!(
            load_workspace_batch(None, &mut workspace, &|| false)
                .unwrap()
                .is_none()
        );
        assert!(workspace.instruction_already_loaded(&rule));
    }

    /// `FileEditTool.ts:329-343`: a non-unique `old_string` without
    /// `replace_all` is refused with the confidence sentence the oracle prints,
    /// not by replacing the first match.
    #[test]
    fn edit_requires_a_unique_match_without_replace_all() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "x\nx\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        let error = execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"a.txt","old_string":"x","new_string":"y"}),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("Found 2 matches"),
            "legacy's multi-match sentence: {error}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "x\nx\n",
            "a refused edit must not touch the file"
        );
    }

    #[test]
    fn escaping_parent_is_denied() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        fs::create_dir(&child).unwrap();
        let mut workspace = Workspace::new(&child, &[]).unwrap();
        let error =
            execute(&mut workspace, "Read", &json!({"file_path":"../outside"})).unwrap_err();
        assert!(
            error.to_string().contains("outside the workspace"),
            "{error}"
        );
    }

    // ─── team-memory secret guard, driven through the real Write/Edit entry ───
    //
    // Structurally-fake credentials only (a known prefix plus filler of the
    // right length and alphabet), and a tempdir workspace plus a tempdir team
    // root — the operator's real `~/.claude` / `~/.codeness` tree is never
    // referenced, written to, or used as a resolution base.
    //
    // Every case here exists because `check_team_mem_secrets` shipped in lane
    // `secretguard` with NO caller (verified: it appears in 0 files outside
    // `rust/tools/team.rs`), which the parked-module rule counts as no
    // capability. These are the tests that would have caught that: they call
    // `execute`, not the helper.

    /// Process environment is global, so the opt-in is mutated under a lock and
    /// restored to exactly what was found — including its absence.
    fn team_mem_env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct OptIn(Option<std::ffi::OsString>);

    impl OptIn {
        fn set(value: Option<&Path>) -> Self {
            let saved = std::env::var_os(super::super::team::TEAM_MEMORY_DIR_ENV);
            // SAFETY: held under `team_mem_env_lock()` for the guard's lifetime,
            // and Drop puts back exactly the prior value or removes it, so no
            // other test observes a mutation it cannot undo.
            unsafe {
                match value {
                    Some(path) => {
                        std::env::set_var(super::super::team::TEAM_MEMORY_DIR_ENV, path.as_os_str())
                    }
                    None => std::env::remove_var(super::super::team::TEAM_MEMORY_DIR_ENV),
                }
            }
            Self(saved)
        }

        fn set_raw(value: Option<&str>) -> Self {
            let saved = std::env::var_os(super::super::team::TEAM_MEMORY_DIR_ENV);
            // SAFETY: as above — under the lock, restored verbatim.
            unsafe {
                match value {
                    Some(value) => {
                        std::env::set_var(super::super::team::TEAM_MEMORY_DIR_ENV, value)
                    }
                    None => std::env::remove_var(super::super::team::TEAM_MEMORY_DIR_ENV),
                }
            }
            Self(saved)
        }
    }

    impl Drop for OptIn {
        fn drop(&mut self) {
            // SAFETY: the paired lock guard is still alive (field order in the
            // caller: lock declared before the OptIn).
            unsafe {
                match self.0.take() {
                    Some(value) => {
                        std::env::set_var(super::super::team::TEAM_MEMORY_DIR_ENV, value)
                    }
                    None => std::env::remove_var(super::super::team::TEAM_MEMORY_DIR_ENV),
                }
            }
        }
    }

    /// Legacy's exact refusal, byte-for-byte — pinned as a literal here rather
    /// than pulled from the scanner so a change to the generated string has to
    /// break this test too. Verified against the real TypeScript by
    /// `.tmp-vim-probe/secretguard-oracle.ts`.
    const LEGACY_REFUSAL: &str = "Content contains potential secrets (GitHub PAT) and cannot be written to team memory. Team memory is shared with all repository collaborators. Remove the sensitive content and try again.";

    fn fake_github_pat() -> String {
        format!("ghp_{}", "a".repeat(36))
    }

    /// A workspace whose `team/` subdirectory is the configured team root.
    fn team_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        let team = workspace.join("team");
        fs::create_dir_all(team.join("nested")).unwrap();
        (root, workspace, team)
    }

    #[test]
    fn write_refuses_a_secret_under_the_team_root_when_opted_in() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, team) = team_fixture();
        let _opt_in = OptIn::set(Some(&team));
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        let error = execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/notes.md", "content": format!("token: {}\n", fake_github_pat())}),
        )
        .expect_err("a team-memory write carrying a secret must be refused");
        assert_eq!(error.to_string(), LEGACY_REFUSAL, "byte-exact legacy text");
        assert!(
            !team.join("notes.md").exists(),
            "a refusal must not leave a partial file behind"
        );
        // The nested case: containment is per-component and depth-agnostic.
        let nested = execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/nested/deep.md", "content": fake_github_pat()}),
        )
        .expect_err("a nested team-memory file is still team memory");
        assert_eq!(nested.to_string(), LEGACY_REFUSAL);
        // A clean team-memory write is allowed, so the block is content-driven
        // and the directory is not simply off-limits.
        execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/clean.md", "content": "deploys go on Mondays\n"}),
        )
        .expect("clean team memory must stay writable");
        assert!(team.join("clean.md").is_file());
    }

    #[test]
    fn the_same_write_succeeds_when_the_opt_in_is_unset() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, team) = team_fixture();
        let _opt_in = OptIn::set(None);
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/notes.md", "content": format!("token: {}\n", fake_github_pat())}),
        )
        .expect("TEAMMEM compiles false in this restore, so the default is inert");
        assert_eq!(
            fs::read_to_string(team.join("notes.md")).unwrap(),
            format!("token: {}\n", fake_github_pat())
        );
        // Blank and whitespace-only read as unset too — never as "everything is
        // team memory".
        for blank in ["", "   "] {
            let _blank = OptIn::set_raw(Some(blank));
            execute(
                &mut session,
                "Write",
                &json!({"file_path": "team/blank.md", "content": fake_github_pat()}),
            )
            .expect("a blank opt-in is inert");
            assert!(team.join("blank.md").is_file(), "{blank:?} read as a root");
        }
    }

    /// The off-team half of the condition, which is the one that matters for
    /// collateral damage: an over-broad match would refuse ordinary source
    /// files. `team-evil` and `teamx` are the prefix-attack spellings legacy's
    /// trailing-separator trick rejects.
    #[test]
    fn a_write_outside_the_team_root_is_never_touched_even_when_opted_in() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, team) = team_fixture();
        let _opt_in = OptIn::set(Some(&team));
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        fs::create_dir_all(workspace.join("team-evil")).unwrap();
        fs::create_dir_all(workspace.join("teamx")).unwrap();
        for relative in [
            "src/config.ts",
            "team-evil/notes.md",
            "teamx/notes.md",
            "team.md",
        ] {
            fs::create_dir_all(workspace.join(relative).parent().unwrap()).unwrap();
            execute(
                &mut session,
                "Write",
                &json!({"file_path": relative, "content": format!("k = {}\n", fake_github_pat())}),
            )
            .unwrap_or_else(|error| {
                panic!("{relative} is not team memory, so it must write: {error}")
            });
        }
        assert!(workspace.join("src/config.ts").is_file());
        assert!(workspace.join("team-evil/notes.md").is_file());
        assert!(workspace.join("teamx/notes.md").is_file());
        assert!(workspace.join("team.md").is_file());
        // Traversal back out is off-team, and traversal in from outside is not a
        // way to dodge the guard either way.
        let escaped = execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/nested/../../team/escaped.md", "content": fake_github_pat()}),
        );
        assert_eq!(
            escaped.err().map(|error| error.to_string()),
            Some(LEGACY_REFUSAL.to_owned()),
            "a lexical traversal that resolves back INTO team memory is still team memory"
        );
    }

    /// Two orderings legacy has and a naive port would not: the guard runs
    /// BEFORE the read-before-write requirement, and it scans `new_string`
    /// rather than the merged document.
    #[test]
    fn edit_refuses_before_any_read_check_and_scans_only_the_incoming_string() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, team) = team_fixture();
        let _opt_in = OptIn::set(Some(&team));
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        let target = team.join("notes.md");
        let stored = format!("token: {}\n", fake_github_pat());
        fs::write(&target, &stored).unwrap();

        // 1. Ordering. The file exists and was never read, and the incoming
        //    string is a second secret: the SECRET message must win, because
        //    `checkTeamMemSecrets` is the first check in legacy's
        //    `validateInput` (`FileEditTool.ts:144`), ahead of the staleness
        //    checks at `FileWriteTool.ts:199`.
        let error = execute(
            &mut session,
            "Edit",
            &json!({"file_path":"team/notes.md","old_string":"token","new_string":fake_github_pat()}),
        )
        .expect_err("introducing a secret must be refused");
        assert_eq!(error.to_string(), LEGACY_REFUSAL, "and it is byte-exact");
        assert_eq!(fs::read_to_string(&target).unwrap(), stored, "no write");

        // 2. Incoming-text semantics. Same file, same missing read, but a CLEAN
        //    new_string: the guard must NOT fire, so the next check's message is
        //    what surfaces. Had this port scanned the merged document, it would
        //    have refused here and diverged from legacy.
        let error = execute(
            &mut session,
            "Edit",
            &json!({"file_path":"team/notes.md","old_string":"token","new_string":"key"}),
        )
        .expect_err("the read check still applies");
        assert!(
            error.to_string().starts_with("File has not been read yet."),
            "the guard stayed out of the way and let the next check speak: {error}"
        );

        // 3. With the read recorded, the clean edit lands — and the RESULT still
        //    contains the stored secret, which is legacy's behaviour: it refuses
        //    introducing one, not leaving one in place.
        session.record_read(target.clone(), stored.clone());
        execute(
            &mut session,
            "Edit",
            &json!({"file_path":"team/notes.md","old_string":"token","new_string":"key"}),
        )
        .expect("a clean new_string must not be refused because of existing content");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            stored.replace("token", "key")
        );

        // 4. Same seam on the Write side: it scans `content` (FileWriteTool
        //    passes content) and refuses before the read check as well.
        let error = execute(
            &mut session,
            "Write",
            &json!({"file_path": "team/notes.md", "content": "fresh\n"}),
        )
        .expect("Write's guard is content-driven; a clean overwrite is not its concern");
        let _ = error;
    }

    /// A `Read` has no guard in legacy at all.
    #[test]
    fn read_is_unguarded() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, team) = team_fixture();
        fs::write(team.join("stored.md"), format!("{}\n", fake_github_pat())).unwrap();
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        let _opt_in = OptIn::set(Some(&team));
        let text = execute(
            &mut session,
            "Read",
            &json!({"file_path": "team/stored.md"}),
        )
        .expect("reading a team-memory file is not a secret-introducing write");
        assert!(text.contains("ghp_"), "the read must return the bytes");
    }

    /// The wiring's own contract, stated as a test so it cannot be "helpfully"
    /// inverted later: the default build is INERT. This is not a claim that the
    /// product is secure by default — legacy's `feature('TEAMMEM')` compiles
    /// false here, so parity is OFF, and the guard only exists for an operator
    /// who opts in.
    #[test]
    fn default_build_is_inert_by_design_not_by_accident() {
        let _lock = team_mem_env_lock();
        let (_root, workspace, _team) = team_fixture();
        let _unset = OptIn::set(None);
        let mut session = Workspace::new(&workspace, &[]).unwrap();
        for (name, input) in [
            (
                "Write",
                json!({"file_path": "team/a.md", "content": fake_github_pat()}),
            ),
            (
                "Edit",
                json!({"file_path": "team/a.md", "old_string": "a", "new_string": fake_github_pat()}),
            ),
        ] {
            let outcome = execute(&mut session, name, &input);
            assert!(
                !outcome
                    .as_ref()
                    .is_err_and(|error| error.to_string() == LEGACY_REFUSAL),
                "{name} must not enforce the team-memory guard with no opt-in: {outcome:?}"
            );
        }
        assert_eq!(
            super::super::team::TEAM_MEMORY_DIR_ENV,
            "CODENESS_TEAM_MEMORY_DIR"
        );
        assert_eq!(
            crate::prompt_memory::team_mem_root_for_opt_in(None, None),
            None,
            "no opt-in value can ever produce a root"
        );
    }

    #[test]
    fn pdf_page_range_parses_like_the_legacy_helper() {
        assert_eq!(
            parse_pdf_page_range("5"),
            Some(PdfPageRange {
                first: 5,
                last: Some(5)
            })
        );
        assert_eq!(
            parse_pdf_page_range(" 1-10 "),
            Some(PdfPageRange {
                first: 1,
                last: Some(10)
            })
        );
        assert_eq!(
            parse_pdf_page_range("3-"),
            Some(PdfPageRange {
                first: 3,
                last: None
            })
        );
        for invalid in ["", "0", "0-2", "a", "2-1", "1-x", "--2", "1-2-3"] {
            assert_eq!(parse_pdf_page_range(invalid), None, "{invalid:?}");
        }
        assert_eq!(
            validate_pdf_pages("1-20").unwrap(),
            PdfPageRange {
                first: 1,
                last: Some(20)
            }
        );
        assert!(
            validate_pdf_pages("1-21")
                .unwrap_err()
                .to_string()
                .contains("exceeds maximum of 20 pages"),
            "the 20-page ceiling is legacy's"
        );
        assert!(
            validate_pdf_pages("3-")
                .unwrap_err()
                .to_string()
                .contains("exceeds maximum of 20 pages"),
            "open-ended ranges always exceed the ceiling, as in validateInput"
        );
        assert_eq!(format_file_size(512), "512 bytes");
        assert_eq!(format_file_size(1536), "1.5KB");
        assert_eq!(format_file_size(1024 * 1024), "1MB");
    }

    #[test]
    fn read_pages_validates_before_touching_the_file() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("doc.pdf"), "not really a pdf").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        for pages in ["0", "1-21", "nope"] {
            let error = execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"doc.pdf", "pages": pages}),
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("Invalid pages parameter")
                    || error.contains("exceeds maximum of 20 pages"),
                "{pages:?}: {error}"
            );
        }
        assert!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"doc.pdf", "pages": 3})
            )
            .unwrap_err()
            .to_string()
            .contains("pages must be a string")
        );
    }

    /// The coupling test for line 8 of [`READ_DESCRIPTION`] — "Results are
    /// returned using cat -n format, with line numbers starting at 1". Before
    /// this lane `read_lines` returned the slice verbatim with no prefix at all,
    /// so the sentence advertised a behaviour the tool did not have (the Glob
    /// `--sort=modified` pattern).
    ///
    /// Every expectation below is copied from `.tmp-vim-probe/r50-l8/
    /// _read-semantics.json`, which `.tmp-r50l8-readsem.ts` produced by calling
    /// the REAL `FileReadTool.call` and passing its result to
    /// `mapToolResultToToolResultBlockParam` under bun. They are not derived from
    /// reading the TypeScript, and the four non-obvious ones are exactly where a
    /// hand-rolled numbering would differ:
    ///
    /// * the trailing empty line a final `\n` produces,
    /// * `offset: 0` labelling the first line `0`,
    /// * `limit` counting lines of the terminator-stripped model,
    /// * CRLF arriving as LF.
    #[test]
    fn read_output_is_numbered_exactly_as_legacy() {
        let cases: &[(&str, Option<usize>, Option<usize>, &str)] = &[
            (
                "one\ntwo\nthree\n",
                None,
                None,
                "1\tone\n2\ttwo\n3\tthree\n4\t",
            ),
            ("one\ntwo\nthree", None, None, "1\tone\n2\ttwo\n3\tthree"),
            (
                "one\ntwo\nthree\n",
                Some(0),
                None,
                "0\tone\n1\ttwo\n2\tthree\n3\t",
            ),
            (
                "one\ntwo\nthree\n",
                Some(1),
                None,
                "1\tone\n2\ttwo\n3\tthree\n4\t",
            ),
            ("one\ntwo\nthree\n", Some(2), None, "2\ttwo\n3\tthree\n4\t"),
            ("one\ntwo\nthree\n", None, Some(2), "1\tone\n2\ttwo"),
            ("one\n\nthree\n", None, None, "1\tone\n2\t\n3\tthree\n4\t"),
            ("one\r\ntwo\r\n", None, None, "1\tone\n2\ttwo\n3\t"),
            // A file that is a single newline is two blank lines, not one — the
            // empty-result shortcut must not swallow it.
            ("\n", None, None, "1\t\n2\t"),
            // `limit` reaching past the end clamps rather than inventing lines —
            // measured `offset2_limit5_on_two_lines`
            // (`.tmp-vim-probe/r50-l8/_read-semantics2.json`): legacy selects the
            // two lines `two` and `""` and numbers both.
            ("one\ntwo\n", Some(2), Some(5), "2\ttwo\n3\t"),
            // The empty file takes the mapper's offset branch — measured
            // `empty_noOffset` in `.tmp-r70/probe4.ts`: `totalLines` is 1 even
            // for a zero-byte file, so "the contents are empty" is unreachable.
            (
                "",
                None,
                None,
                "<system-reminder>Warning: the file exists but is shorter than the provided offset (1). The file has 1 lines.</system-reminder>",
            ),
            // An offset past the end selects nothing, so the same stub with the
            // requested offset and the file's real line count.
            (
                "one\ntwo\n",
                Some(50),
                None,
                "<system-reminder>Warning: the file exists but is shorter than the provided offset (50). The file has 3 lines.</system-reminder>",
            ),
        ];
        for (content, offset, limit, expected) in cases {
            assert_eq!(
                &render_read_output(content, *offset, *limit),
                expected,
                "content={content:?} offset={offset:?} limit={limit:?}"
            );
        }
    }

    /// Case 2 of legacy's mapper: an empty file. The exact bytes come from
    /// `.tmp-r70/probe4.ts` (`empty`), which drove the real
    /// `FileReadTool.call()` and then `mapToolResultToToolResultBlockParam`
    /// under bun and printed `JSON.stringify(wire.content)`. The assertion is on
    /// the whole string, not a `contains`, because the failure mode this guards
    /// is a NEARLY-right reminder — a wrapping newline, a trailing period, or
    /// `line`/`lines` agreement.
    ///
    /// Note which of the mapper's two stubs this hits. `data.file.totalLines` is
    /// 1 for a zero-byte file (`readFileInRange.ts:166-179` increments the line
    /// index unconditionally after the residual fragment), so the
    /// `totalLines === 0` "contents are empty" branch never fires for a real
    /// read. The wording below is the offset branch, exactly as legacy produces.
    #[test]
    fn an_empty_read_carries_legacys_offset_warning_verbatim() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("empty.txt"), "").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(&mut workspace, "Read", &json!({"file_path": "empty.txt"})).unwrap();
        assert_eq!(
            output,
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (1). The file has 1 lines.</system-reminder>"
        );
        // Byte-equal to the mapper helper the rest of the tree calls, so the
        // reminder cannot drift between the two renderers (this module's and
        // `attachments::format_file_read_tool_result`).
        assert_eq!(
            output,
            crate::attachments::format_file_read_tool_result(
                &crate::attachments::FileReadTextFile {
                    file_path: "empty.txt".into(),
                    content: String::new(),
                    num_lines: 1,
                    start_line: 1,
                    total_lines: 1,
                },
                true,
                true,
            )
        );
    }

    /// Case 3 of legacy's mapper: an offset past EOF selects no lines, so the
    /// content is falsy and the warning names BOTH the requested offset and the
    /// file's real length. Measured `past50` in `.tmp-r70/probe4.ts`:
    /// `offset: 50` on `"one\ntwo\n"` → `(50, 3)`. The two numbers come from
    /// different places (raw parameter vs line count), which is why a test that
    /// only checked one of them would pass on a broken helper.
    #[test]
    fn an_offset_past_eof_names_the_requested_offset_and_the_real_line_count() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("two.txt"), "one\ntwo\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path": "two.txt", "offset": 50})
            )
            .unwrap(),
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (50). The file has 3 lines.</system-reminder>"
        );
        // `offset: 0` is legal and is echoed as `0`, not defaulted to 1 — the
        // same raw-parameter rule the numbering branch follows.
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            render_read_output("", Some(0), None),
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (0). The file has 1 lines.</system-reminder>"
        );
        // And the `totalLines === 0` branch, unreachable from a real read but
        // present in the mapped function, still renders its own wording.
        assert_eq!(
            empty_read_warning(7, 0),
            "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>"
        );
    }

    /// The control: a NON-empty read must not gain any warning. This is the
    /// assertion that proves the reminder did not leak into the normal path, and
    /// it is written as a byte comparison against the pre-change output rather
    /// than a `!contains` so a change in the numbering cannot slip through.
    ///
    /// The expected text is the numbering measurement already pinned in
    /// [`read_output_is_numbered_exactly_as_legacy`]; nothing about the trailing
    /// empty numbered line changes here.
    #[test]
    fn a_non_empty_read_gains_no_warning() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(&mut workspace, "Read", &json!({"file_path": "a.txt"})).unwrap();
        assert_eq!(output, expected_read("1\tone\n2\ttwo\n3\t"));
        // PROTO-008 means the content now DOES carry a `<system-reminder>` (the
        // malware notice); what must never appear on a non-empty read is the
        // empty/offset WARNING the empty branch substitutes.
        assert!(
            !output.contains("Warning: the file exists"),
            "the empty-read warning leaked into the normal path: {output:?}"
        );
        assert!(output.ends_with(CYBER_RISK_MITIGATION_REMINDER));
        // The same control through the executor for a ranged read that still
        // selects content — the branch is on the selected text, not on `offset`
        // being present.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path": "a.txt", "offset": 2})
            )
            .unwrap(),
            expected_read("2\ttwo\n3\t")
        );
        // A file whose single selected line is empty is still falsy content and
        // therefore still a warning — `offset: 3` selects `[]` from two lines plus
        // the terminator, measured `past5e`-style. This is the boundary the
        // control must not swallow: `"\n"` with no offset is TWO lines and stays
        // numbered, but this selection is empty.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path": "a.txt", "offset": 4})
            )
            .unwrap(),
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (4). The file has 3 lines.</system-reminder>"
        );
    }

    /// The sentence in [`READ_DESCRIPTION`] and the one in [`EDIT_DESCRIPTION`]
    /// must not be edited independently: Edit's bullet tells the model the prefix
    /// format is "line number + tab", and the only thing that makes that true is
    /// the `\t` in [`render_read_output`]. If Read's format changes, Edit's
    /// instruction becomes a lie about the tool it just described.
    #[test]
    fn the_read_and_edit_prompts_agree_on_the_line_prefix_format() {
        assert!(
            READ_DESCRIPTION.contains("cat -n format, with line numbers starting at 1"),
            "re-capture READ_DESCRIPTION if legacy's wording changed"
        );
        assert!(
            EDIT_DESCRIPTION.contains("The line number prefix format is: line number + tab."),
            "re-capture EDIT_DESCRIPTION if legacy's wording changed"
        );
        // Behaviour: the separator the two sentences name is the one emitted.
        assert_eq!(render_read_output("a\nb", None, None), "1\ta\n2\tb");
        // And the numbering really is what the Read result carries, not just what
        // the helper returns — the executor is the contract.
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "a\nb").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path": "a.txt"})).unwrap(),
            expected_read(&render_read_output("a\nb", None, None))
        );
    }

    /// [`WRITE_DESCRIPTION`] must stay the legacy bytes. 618 chars but **620
    /// bytes** because of one U+2014, so the byte assertion is the one that
    /// matters; a `chars`-only check would pass on an ASCII hyphen.
    #[test]
    fn write_description_is_the_legacy_prompt_verbatim() {
        let bytes = WRITE_DESCRIPTION.as_bytes();
        assert_eq!(bytes.len(), 620, "Write prompt byte length drifted");
        assert_eq!(
            WRITE_DESCRIPTION.chars().count(),
            618,
            "the capture is 618 chars / 620 bytes"
        );
        assert!(
            bytes.len() - WRITE_DESCRIPTION.chars().count() == 2,
            "exactly one 3-byte em dash, as captured"
        );
        assert!(WRITE_DESCRIPTION.contains('\u{2014}'));
        assert!(!bytes.contains(&b'\r'));
        assert!(!WRITE_DESCRIPTION.ends_with('\n'));
        let lines: Vec<&str> = WRITE_DESCRIPTION.lines().collect();
        assert_eq!(lines.len(), 8, "{lines:?}");
        assert_eq!(lines[0], "Writes a file to the local filesystem.");
        assert_eq!(lines[2], "Usage:");
        assert!(lines[5].starts_with("- Prefer the Edit tool for modifying existing files"));
    }

    /// [`EDIT_DESCRIPTION`] must stay the legacy bytes — including the ONE
    /// character that no eye catches: the pre-read bullet ends with a trailing
    /// space in legacy (`prompt.ts:5`), which is why the text is 1095 and not
    /// 1094 bytes. That is why the constant is a `concat!` with an explicit
    /// `" \n"` fragment instead of a literal carrying invisible whitespace.
    #[test]
    fn edit_description_is_the_legacy_prompt_verbatim() {
        let bytes = EDIT_DESCRIPTION.as_bytes();
        assert_eq!(bytes.len(), 1095, "Edit prompt byte length drifted");
        assert_eq!(bytes.len(), EDIT_DESCRIPTION.chars().count());
        assert!(!bytes.contains(&b'\r'));
        assert!(!EDIT_DESCRIPTION.ends_with('\n'));
        // The trailing space, stated as its own assertion so a failure says which
        // promise broke rather than just "length changed".
        assert!(
            EDIT_DESCRIPTION.contains("without reading the file. \n"),
            "legacy's pre-read bullet ends with a SPACE before the newline"
        );
        let lines: Vec<&str> = EDIT_DESCRIPTION.lines().collect();
        assert_eq!(lines.len(), 9, "{lines:?}");
        assert_eq!(lines[0], "Performs exact string replacements in files.");
        assert!(lines[4].contains("The line number prefix format is: line number + tab."));
        assert!(lines[7].starts_with("- The edit will FAIL if `old_string` is not unique"));
    }

    /// [`READ_DESCRIPTION`] must stay the legacy bytes, and must stay the
    /// DEFAULT-limits rendering. sha256 of the capture is
    /// `5c903c060a6d4f7f191ba7a5fc8553b28fcae15c302e7d143a073332821640fd`;
    /// pinning the digest (not just a length) is what makes an edit that keeps
    /// the byte count — e.g. swapping the 3-line offset sentence for another of
    /// the same length — still fail.
    #[test]
    fn read_description_is_the_legacy_prompt_verbatim() {
        use sha2::Digest;
        let bytes = READ_DESCRIPTION.as_bytes();
        assert_eq!(bytes.len(), 1680, "Read prompt byte length drifted");
        assert_eq!(bytes.len(), READ_DESCRIPTION.chars().count());
        let digest = sha2::Sha256::digest(bytes);
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex, "5c903c060a6d4f7f191ba7a5fc8553b28fcae15c302e7d143a073332821640fd",
            "READ_DESCRIPTION is no longer the captured legacy bytes"
        );
        assert!(!bytes.contains(&b'\r'));
        assert!(!READ_DESCRIPTION.ends_with('\n'));
        let lines: Vec<&str> = READ_DESCRIPTION.lines().collect();
        assert_eq!(lines.len(), 14, "{lines:?}");
        // The two clauses that the DEFAULT limits resolve to nothing: assert their
        // ABSENCE, because their presence would mean the port is pinned to a
        // GrowthBook-override configuration rather than the default one.
        assert!(
            lines[5].ends_with("beginning of the file"),
            "includeMaxSizeInPrompt is undefined by default, so no size clause: {:?}",
            lines[5]
        );
        assert!(
            !READ_DESCRIPTION.contains("will return an error; use offset and limit"),
            "the size clause belongs to the tengu_amber_wren override, not the default"
        );
        assert!(
            lines[6].contains("it's recommended to read the whole file"),
            "targetedRangeNudge defaults falsy, so OFFSET_INSTRUCTION_DEFAULT is used"
        );
        // The claim this port had to make true.
        assert_eq!(
            lines[7],
            "- Results are returned using cat -n format, with line numbers starting at 1"
        );
        // isPDFSupported() was true at capture time: the bullet is present.
        assert!(lines[9].starts_with("- This tool can read PDF files (.pdf)."));
    }

    // -- file_unchanged dedup (`FileReadTool.ts:523-573`) ---------------------

    /// The constant is legacy's bytes, measured rather than retyped.
    ///
    /// `.loop/r90-laneA/pdf-text-probe.ts` ran the real
    /// `mapToolResultToToolResultBlockParam` on a `file_unchanged` result:
    /// **156 bytes, 154 characters, one non-ASCII code point (`U+2014` at index
    /// 116)**. The byte count is the load-bearing assertion — swapping the dash
    /// for `-` keeps the character count and changes the byte count.
    #[test]
    fn file_unchanged_stub_matches_the_legacy_bytes() {
        assert_eq!(FILE_UNCHANGED_STUB.len(), 156);
        assert_eq!(FILE_UNCHANGED_STUB.chars().count(), 154);
        let non_ascii: Vec<char> = FILE_UNCHANGED_STUB
            .chars()
            .filter(|ch| !ch.is_ascii())
            .collect();
        assert_eq!(non_ascii, ['\u{2014}']);
        assert_eq!(
            FILE_UNCHANGED_STUB.chars().position(|ch| ch == '\u{2014}'),
            Some(116)
        );
    }

    /// The helper the integration assertions below use so the process-global
    /// session model cannot make a test's expected bytes disagree with what
    /// `execute` produced.
    fn expected_read(text: &str) -> String {
        let mut output = text.to_owned();
        append_file_read_mitigation(&mut output, mitigation_model().as_deref());
        output
    }

    /// Legacy's reminder bytes, measured: 340 UTF-8 bytes, and the live wire
    /// differential is exactly 4751 - 4411 = 340
    /// (`E:/tmp-a6/l5b-legacy-sonnet-wire.jsonl` vs the Rust capture).
    #[test]
    fn file_read_cyber_risk_reminder_matches_the_legacy_bytes() {
        assert_eq!(CYBER_RISK_MITIGATION_REMINDER.len(), 340);
        assert_eq!(
            CYBER_RISK_MITIGATION_REMINDER,
            "\n\n<system-reminder>\nWhenever you read a file, you should consider whether it would be considered malware. You CAN and SHOULD provide analysis of malware, what it is doing. But you MUST refuse to improve or augment the code. You can still analyze existing code, write reports, or answer questions about the code behavior.\n</system-reminder>\n"
        );
        assert!(CYBER_RISK_MITIGATION_REMINDER.starts_with("\n\n<system-reminder>\n"));
        assert!(CYBER_RISK_MITIGATION_REMINDER.ends_with("</system-reminder>\n"));
    }

    /// The gate over the five model spellings measured against the real legacy
    /// mapper (`E:/tmp-a6/l5b-mapper-probe.ts`). `opus` resolving through
    /// `ANTHROPIC_DEFAULT_OPUS_MODEL` is covered by the code path but left to
    /// the process environment here: the explicit ids below are the contract.
    #[test]
    fn file_read_cyber_risk_reminder_follows_the_legacy_model_exemption() {
        // Non-exempt: +340.
        for model in ["claude-sonnet-4-6", "my-opus-4-6-clone", "opus-4-6"] {
            let mut output = "1\talpha".to_owned();
            append_file_read_mitigation(&mut output, Some(model));
            assert_eq!(
                output.len(),
                "1\talpha".len() + 340,
                "{model} must carry the reminder"
            );
            assert!(output.ends_with(CYBER_RISK_MITIGATION_REMINDER), "{model}");
        }
        // Exempt: canonical `claude-opus-4-6`, including a Bedrock/Vertex ARN
        // and a dated snapshot (`firstPartyNameToCanonical`'s substring rule).
        for model in [
            "claude-opus-4-6",
            "us.anthropic.claude-opus-4-6-v1",
            "CLAUDE-OPUS-4-6-20260101",
        ] {
            let mut output = "1\talpha".to_owned();
            append_file_read_mitigation(&mut output, Some(model));
            assert_eq!(output, "1\talpha", "{model} must stay exempt");
        }
        // No model setting: legacy's default loop model is a Sonnet.
        let mut output = "1\talpha".to_owned();
        append_file_read_mitigation(&mut output, None);
        assert!(output.ends_with(CYBER_RISK_MITIGATION_REMINDER));
        // The offset/empty warnings are not text-arm content and never gain it.
        let mut warning = empty_read_warning(9, 3);
        append_file_read_mitigation(&mut warning, Some("claude-sonnet-4-6"));
        assert_eq!(
            warning,
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (9). The file has 3 lines.</system-reminder>"
        );
    }

    /// End-to-end through `execute`: a normal text Read carries the reminder,
    /// and the deduped second read stays the bare stub (legacy never appends
    /// to `file_unchanged`).
    #[test]
    fn a_text_read_carries_the_reminder_but_the_unchanged_stub_does_not() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let first = execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        assert_eq!(first, expected_read("1\tone\n2\ttwo\n3\t"));
        let second = execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        assert_eq!(second, FILE_UNCHANGED_STUB);
    }

    /// A second identical Read returns exactly the stub, and nothing else: no
    /// numbered content, no note. Legacy's tool_result is `content:
    /// FILE_UNCHANGED_STUB` and nothing more (`FileReadTool.ts:686-690`).
    #[test]
    fn an_identical_second_read_returns_only_the_unchanged_stub() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            expected_read("1\tone\n2\ttwo\n3\t")
        );
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            FILE_UNCHANGED_STUB
        );
        // Same range again, with offset and limit spelled out.
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            FILE_UNCHANGED_STUB
        );
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1,"limit":2})
            )
            .unwrap(),
            expected_read("1\tone\n2\ttwo")
        );
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1,"limit":2})
            )
            .unwrap(),
            FILE_UNCHANGED_STUB
        );
    }

    /// A changed mtime defeats the dedup even though the range matches: the
    /// content in context may no longer be current (`:556-557`).
    #[test]
    fn a_touched_file_never_dedups() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        fs::write(&path, "one\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            expected_read("1\tone\n2\t")
        );
        // One new byte, and an mtime well clear of the recorded one so a
        // coarse (second-resolution) filesystem clock cannot hide the change.
        fs::write(&path, "one\ntwo\n").unwrap();
        let handle = fs::File::options().append(true).open(&path).unwrap();
        handle
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(2))
            .unwrap();
        drop(handle);
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            expected_read("1\tone\n2\ttwo\n3\t")
        );
    }

    /// An `Edit`-seeded entry carries no range, so the following same-range
    /// Read returns full content, never the stub. This is the case legacy calls
    /// out explicitly (`FileReadTool.ts:543-556`): the entry's mtime is the
    /// POST-edit one, so deduping would point the model at pre-edit content.
    #[test]
    fn an_edit_seeded_entry_never_dedups_the_next_read() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(root.path().join("b.txt"), "x\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        // A real Read arms dedup for both files...
        execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap();
        execute(&mut workspace, "Read", &json!({"file_path":"b.txt"})).unwrap();
        // ... and an Edit/Write replaces the entry with an un-ranged one, so the
        // very next Read must send content again.
        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"a.txt","old_string":"one","new_string":"ONE"}),
        )
        .unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"a.txt"})).unwrap(),
            expected_read("1\tONE\n2\ttwo\n3\t")
        );
        execute(
            &mut workspace,
            "Write",
            &json!({"file_path":"b.txt","content":"y\n"}),
        )
        .unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"b.txt"})).unwrap(),
            expected_read("1\ty\n2\t")
        );
    }

    /// `offset` matching but `limit` differing is not a range match
    /// (`:552-553` compares both).
    #[test]
    fn a_limit_mismatch_never_dedups() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1,"limit":2})
            )
            .unwrap(),
            expected_read("1\tone\n2\ttwo")
        );
        // Same offset, different limit: full content, sliced differently.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1,"limit":3})
            )
            .unwrap(),
            expected_read("1\tone\n2\ttwo\n3\tthree")
        );
        // Same offset, no limit at all: also not a match.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1})
            )
            .unwrap(),
            expected_read("1\tone\n2\ttwo\n3\tthree\n4\t")
        );
        // And the exact range still dedups.
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"a.txt","offset":1})
            )
            .unwrap(),
            FILE_UNCHANGED_STUB
        );
    }

    /// A partial-view entry does not dedup, and a real Read clears the flag so
    /// the next identical Read does (`FileReadTool.ts:549`).
    ///
    /// An instruction attachment records `partial_view: true` with no range, so
    /// either disqualifier alone would refuse; the isolated proof that the FLAG
    /// is checked is `read_is_unchanged_requires_a_read_seeded_range_and_the_same_mtime`
    /// in `workspace.rs`, which builds an entry carrying both.
    #[test]
    fn a_partial_view_never_dedups() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        fs::write(&path, "body\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        workspace.record_instruction_attachment(path.clone(), "body\n".into(), true);
        assert!(workspace.is_partial_view(&path));
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"CLAUDE.md"})).unwrap(),
            expected_read("1\tbody\n2\t")
        );
        // A real Read clears the flag and arms dedup.
        assert!(!workspace.is_partial_view(&path));
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path":"CLAUDE.md"})).unwrap(),
            FILE_UNCHANGED_STUB
        );
    }

    #[test]
    fn read_pages_is_ignored_for_non_pdf_files() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("notes.txt"), "body\n").unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(
                &mut workspace,
                "Read",
                &json!({"file_path":"notes.txt", "pages":"1-5"})
            )
            .unwrap(),
            // `pages` is ignored for a text file and the text path numbers, so
            // the trailing newline shows up as the empty line 2.
            expected_read("1\tbody\n2\t")
        );
    }

    /// A program name that cannot exist on PATH, so a unit test never spawns
    /// (or depends on) the host's real poppler.
    const MISSING_PDFINFO: &str = "codeness-test-missing-pdfinfo";
    const MISSING_PDFTOPPM: &str = "codeness-test-missing-pdftoppm";

    /// Legacy's `isPDFSupported()` gate (`pdfUtils.ts:59`) and the exact sentence
    /// it throws (`FileReadTool.ts:979-985`). `claude-3-haiku` is a substring
    /// match so provider spellings (Bedrock/Vertex) are covered too.
    #[test]
    fn pdf_document_is_refused_on_claude_3_haiku_with_legacys_sentence() {
        assert!(is_pdf_supported("claude-sonnet-4-5"));
        assert!(is_pdf_supported(""));
        assert!(!is_pdf_supported("claude-3-haiku-20240307"));
        assert!(!is_pdf_supported(
            "bedrock:anthropic.claude-3-haiku-20240307-v1:0"
        ));

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("doc.pdf");
        fs::write(&path, b"%PDF-1.4\n%%EOF\n").unwrap();
        // A refusal must not even read the file, and must carry no block: an
        // error is a plain string result with `is_error`, never an array. The
        // extraction side effect runs first (`:959-977`), but with `pdftoppm`
        // absent it fails silently, exactly as legacy's telemetry-only branch
        // does, so the model sentence is still the tool error.
        let mut messages = Vec::new();
        let error = read_pdf_whole_result(
            &path,
            "claude-3-haiku-20240307",
            MISSING_PDFINFO,
            MISSING_PDFTOPPM,
            &|| false,
            Some(root.path()),
            &mut messages,
        )
        .unwrap_err()
        .to_string();
        assert!(
            messages.is_empty(),
            "a refusal carries no block: {messages:#?}"
        );
        assert_eq!(
            error,
            "Reading full PDFs is not supported with this model. Use a newer model (Sonnet 3.5 v2 or later), \
             or use the pages parameter to read specific page ranges (e.g., pages: \"1-5\", maximum 20 pages per request). \
             Page extraction requires poppler-utils: install with `brew install poppler` on macOS or `apt-get install poppler-utils` on Debian/Ubuntu."
        );
    }

    /// A supported model sends the file itself: one `document` block whose
    /// base64 decodes to exactly the file bytes, plus legacy's metadata text —
    /// and the block is the `newMessages` half, so it does NOT ride in the
    /// tool-result content array (`FileReadTool.ts:999-1016`).
    #[test]
    fn pdf_document_is_sent_as_one_document_block_with_legacys_text() {
        use base64::Engine;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("doc.pdf");
        let bytes: &[u8] = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF\n";
        fs::write(&path, bytes).unwrap();

        let mut messages = Vec::new();
        let text = read_pdf_whole_result(
            &path,
            "claude-sonnet-4-5-20250929",
            MISSING_PDFINFO,
            MISSING_PDFTOPPM,
            &|| false,
            Some(root.path()),
            &mut messages,
        )
        .unwrap();
        assert_eq!(
            text,
            format!("PDF file read: {} ({} bytes)", path.display(), bytes.len())
        );
        assert_eq!(messages.len(), 1, "one newMessages turn: {messages:#?}");
        assert_eq!(messages[0].len(), 1, "one document block: {messages:#?}");
        let crate::api::ContentBlock::Document { media_type, data } = &messages[0][0] else {
            panic!(
                "a whole-document read yields a document block: {:?}",
                messages[0][0]
            );
        };
        assert_eq!(media_type, "application/pdf");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap(),
            bytes
        );
    }

    /// `readPDF`'s own refusals (`pdf.ts:46-86`), reached before any block exists.
    #[test]
    fn pdf_document_reports_legacys_empty_and_header_errors() {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("empty.pdf");
        fs::write(&empty, b"").unwrap();
        let mut messages = Vec::new();
        let error = read_pdf_whole_result(
            &empty,
            "claude-sonnet-4-5",
            MISSING_PDFINFO,
            MISSING_PDFTOPPM,
            &|| false,
            Some(root.path()),
            &mut messages,
        )
        .unwrap_err()
        .to_string();
        assert!(messages.is_empty(), "{messages:#?}");
        assert_eq!(error, format!("PDF file is empty: {}", empty.display()));

        let fake = root.path().join("fake.pdf");
        fs::write(&fake, b"<html>not a pdf</html>").unwrap();
        let error = read_pdf_whole_result(
            &fake,
            "claude-sonnet-4-5",
            MISSING_PDFINFO,
            MISSING_PDFTOPPM,
            &|| false,
            Some(root.path()),
            &mut messages,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            format!(
                "File is not a valid PDF (missing %PDF- header): {}",
                fake.display()
            )
        );
    }

    #[test]
    fn read_pages_reports_the_missing_poppler_runtime() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("doc.pdf");
        fs::write(&path, "not really a pdf").unwrap();
        let error = extract_pdf_pages(
            &path,
            PdfPageRange {
                first: 1,
                last: Some(1),
            },
            "codeness-test-missing-pdftoppm",
            &|| false,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("pdftoppm is not installed"), "{error}");
    }

    /// `/^Pages:\s+(\d+)/m` (`src/utils/pdf.ts:129-134`). The line may appear
    /// anywhere, must start at column zero, and `parseInt` keeps only the
    /// leading digit run; anything else is `null` (`None`).
    #[test]
    fn pdfinfo_page_count_parses_legacys_pages_line() {
        assert_eq!(parse_pdfinfo_page_count("Pages:          12\n"), Some(12));
        assert_eq!(
            parse_pdfinfo_page_count("Title: fixture\nPages: 3\nSize: 4\n"),
            Some(3)
        );
        assert_eq!(parse_pdfinfo_page_count("Pages:\t7"), Some(7));
        assert_eq!(parse_pdfinfo_page_count("Pages: 12x"), Some(12));
        assert_eq!(parse_pdfinfo_page_count("Pages: abc"), None);
        assert_eq!(parse_pdfinfo_page_count("  Pages: 3"), None);
        assert_eq!(parse_pdfinfo_page_count("pages: 3"), None);
        assert_eq!(parse_pdfinfo_page_count("Title: only"), None);
        assert_eq!(parse_pdfinfo_page_count(""), None);
    }

    /// `pageCount > PDF_AT_MENTION_INLINE_THRESHOLD` is strict: ten pages is
    /// allowed, eleven is refused (`FileReadTool.ts:949-954`). A missing or
    /// unparseable count (`None`) never refuses.
    #[test]
    fn pdf_page_count_gate_is_strictly_above_ten() {
        assert_eq!(pdf_page_count_gate(None), None);
        assert_eq!(pdf_page_count_gate(Some(0)), None);
        assert_eq!(pdf_page_count_gate(Some(10)), None);
        assert_eq!(
            pdf_page_count_gate(Some(11)),
            Some(
                "This PDF has 11 pages, which is too many to read at once. \
                 Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). \
                 Maximum 20 pages per request."
                    .to_owned()
            )
        );
    }

    /// `!isPDFSupported() || stats.size > PDF_EXTRACT_SIZE_THRESHOLD`
    /// (`FileReadTool.ts:959-960`): strictly above 3 MiB on a supported model,
    /// and every size on an unsupported one.
    #[test]
    fn pdf_extraction_gate_matches_legacys_size_threshold() {
        assert!(!should_extract_pdf_pages(true, 0));
        assert!(!should_extract_pdf_pages(true, 1));
        assert!(!should_extract_pdf_pages(true, PDF_EXTRACT_SIZE_THRESHOLD));
        assert!(should_extract_pdf_pages(
            true,
            PDF_EXTRACT_SIZE_THRESHOLD + 1
        ));
        assert!(should_extract_pdf_pages(false, 0));
        assert!(should_extract_pdf_pages(false, PDF_EXTRACT_SIZE_THRESHOLD));
    }

    /// A missing `pdfinfo` is silent, not an error (`src/utils/pdf.ts:122-128`:
    /// `execFileNoThrow` resolves `code: 1`, and `getPDFPageCount` returns
    /// `null`). The caller must be able to tell this apart from cancellation.
    #[test]
    fn missing_pdfinfo_yields_no_page_count_and_no_error() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("doc.pdf");
        fs::write(&path, b"%PDF-1.4\n%%EOF\n").unwrap();
        assert_eq!(
            get_pdf_page_count(&path, MISSING_PDFINFO, &|| false).unwrap(),
            None
        );
    }

    /// Decode one [`crate::api::ContentBlock::Image`] data URL into
    /// `(mime, bytes)`. Page images travel as blocks now (legacy's
    /// `newMessages`), so the assertions decode the same payload the wire
    /// encoder (`providers::image_source`) will emit as `source.data`.
    fn image_data_url(block: &crate::api::ContentBlock) -> (&str, Vec<u8>) {
        use base64::Engine;
        let crate::api::ContentBlock::Image(url) = block else {
            panic!("an extracted page is an image block: {block:?}");
        };
        let (mime, data) = url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
            .unwrap_or_else(|| panic!("a page image is a base64 data URL: {url}"));
        (
            mime,
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .expect("the page payload is base64"),
        )
    }

    /// A real JPEG, because `pdf_page_image_blocks` runs the same magic-byte
    /// detection the image arm does: arbitrary bytes would fall back to
    /// `image/png` and quietly pass a weaker assertion.
    fn jpeg_page_bytes(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder;
        let pixels = vec![0x80u8; (width * height * 3) as usize];
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn page_images(root: &Path, count: usize) -> Vec<PathBuf> {
        (1..=count)
            .map(|index| {
                let path = root.join(format!("page-{index}.jpg"));
                fs::write(&path, jpeg_page_bytes(8, 4)).unwrap();
                path
            })
            .collect()
    }

    fn extraction_of(root: &Path, pages: Vec<PathBuf>, original_size: u64) -> PdfExtraction {
        PdfExtraction {
            count: pages.len(),
            output_dir: root.to_path_buf(),
            pages,
            original_size,
        }
    }

    /// A `pdftoppm` stand-in: `-v` reports a version (so
    /// [`extract_pdf_pages`]'s availability probe passes — it accepts a zero
    /// exit OR any stderr), and any other invocation copies `page` to the
    /// `<prefix>-01.jpg` / `<prefix>-02.jpg` names a `-f 1 -l 2` run produces.
    ///
    /// Windows has no `#!/bin/sh`; a `.cmd` shim is what `Command::new` can
    /// actually spawn. Arguments arrive as `%1`…`%N`, so the last one (the output
    /// prefix) is taken by the `for` loop. The unix shell stub was deleted with
    /// the non-Windows targets (round 120).
    fn write_pdftoppm_stub(root: &Path, page: &Path) -> PathBuf {
        let stub = root.join("pdftoppm.cmd");
        fs::write(
            &stub,
            format!(
                "@echo off\r\nif \"%1\"==\"-v\" ( echo pdftoppm version 24 1>&2 & exit /b 0 )\r\nfor %%p in (%*) do set \"PREFIX=%%~p\"\r\ncopy /y \"{}\" \"%PREFIX%-01.jpg\" >nul\r\ncopy /y \"{}\" \"%PREFIX%-02.jpg\" >nul\r\n",
                page.display(),
                page.display()
            ),
        )
        .unwrap();
        stub
    }

    /// The `parts` arm's two halves with no poppler in the loop: the text is
    /// legacy's `FileReadTool.ts:679-685` string and NOTHING else (the
    /// per-path lines this port invented are gone), and the pages arrive as
    /// image blocks in a SEPARATE `newMessages` message (`:916-945`), never in
    /// the tool result. Cross-platform, so it is the test that actually runs
    /// where the `pdftoppm` stub cannot.
    #[test]
    fn pdf_pages_text_is_legacys_and_the_pages_arrive_as_image_blocks() {
        let root = tempfile::tempdir().unwrap();
        let pdf = root.path().join("doc.pdf");
        fs::write(&pdf, "not really a pdf").unwrap();
        let extraction = extraction_of(root.path(), page_images(root.path(), 2), 16);
        let mut messages = Vec::new();
        let message = finish_pdf_pages(&pdf, &extraction, &|| false, &mut messages).unwrap();
        assert_eq!(
            message,
            format!(
                "PDF pages extracted: 2 page(s) from {} (16 bytes)",
                pdf.display()
            )
        );
        assert!(!message.contains("Extracted page images:"), "{message}");
        assert_eq!(
            messages.len(),
            1,
            "legacy appends ONE newMessages message carrying every page block: {messages:#?}"
        );
        let blocks = &messages[0];
        assert_eq!(
            blocks.len(),
            2,
            "one image block per page, no text block: legacy's newMessages content \
             is exactly `imageBlocks` (`FileReadTool.ts:916-945`): {blocks:#?}"
        );
        for block in blocks {
            let (mime, data) = image_data_url(block);
            assert_eq!(mime, "image/jpeg", "{block:?}");
            assert!(!data.is_empty(), "{block:?}");
        }
    }

    /// Extraction and delivery together, through a stub `pdftoppm`, so the
    /// `pdftoppm` → JPEG → block path is exercised end to end rather than only
    /// from a hand-built [`PdfExtraction`]. The stub is a shell script on unix
    /// and a `.cmd` on Windows; if the host cannot launch either, the test
    /// prints the reason and returns instead of failing — the block delivery
    /// itself is still pinned by
    /// [`pdf_pages_text_is_legacys_and_the_pages_arrive_as_image_blocks`].
    #[test]
    fn read_pages_extracts_page_images_through_pdftoppm() {
        let root = tempfile::tempdir().unwrap();
        let page = root.path().join("source.jpg");
        fs::write(&page, jpeg_page_bytes(8, 4)).unwrap();
        let stub = write_pdftoppm_stub(root.path(), &page);
        let pdf = root.path().join("doc.pdf");
        fs::write(&pdf, "not really a pdf").unwrap();
        let mut messages = Vec::new();
        let result = read_pdf_pages_result(
            &pdf,
            PdfPageRange {
                first: 1,
                last: Some(2),
            },
            stub.to_str().unwrap(),
            &|| false,
            Some(root.path()),
            &mut messages,
        );
        let message = match result {
            Ok(message) => message,
            Err(error) if error.to_string().contains("pdftoppm is not installed") => {
                eprintln!(
                    "SKIP read_pages_extracts_page_images_through_pdftoppm: this host cannot launch the stub pdftoppm at {} ({}); pdf_pages_text_is_legacys_and_the_pages_arrive_as_image_blocks covers the block delivery",
                    stub.display(),
                    error
                );
                return;
            }
            Err(error) => panic!("{error}"),
        };
        // Legacy's `case 'parts'` text, and NOTHING else — the per-path lines
        // this port used to append are not in `FileReadTool.ts:679-685`.
        assert_eq!(
            message,
            format!(
                "PDF pages extracted: 2 page(s) from {} (16 bytes)",
                pdf.display()
            )
        );
        assert_eq!(
            messages.len(),
            1,
            "one newMessages turn for the whole page set: {messages:#?}"
        );
        let blocks = &messages[0];
        assert_eq!(
            blocks.len(),
            2,
            "one image block per page and no text block: {blocks:#?}"
        );
        for block in blocks {
            let (mime, data) = image_data_url(block);
            assert_eq!(mime, "image/jpeg", "{block:?}");
            assert!(!data.is_empty(), "{block:?}");
        }
    }

    // -- commit attribution reachability -------------------------------------

    /// Drives the REAL `Edit`/`Write` path and reads back the module holder.
    /// This is the proof that `commit_attribution.rs` has a production caller:
    /// every test inside that module calls the helper directly, which a dead
    /// function could also pass.
    ///
    /// Concurrency note: the holder is process-global and `cargo test` runs tests
    /// in threads, so other `Edit`/`Write` tests in this file record into the SAME
    /// tracker while this one runs (their files live in their own tempdirs, so
    /// they add their own absolute-path keys). Hence the distinctive file names
    /// and the per-suffix assertions — this test never asserts on the whole map.
    #[test]
    fn attribution_records_flow_through_edit_and_write() {
        let _serial = crate::commit_attribution::lock_tracker_for_tests();
        let root = tempfile::tempdir().unwrap();
        let mut session = Workspace::new(root.path(), &[]).unwrap();
        // Both sides of the key computation must be spelled the same way.
        // `Workspace::resolve_file` canonicalizes, and on Windows a raw temp path
        // can carry an 8.3 short component that canonicalization EXPANDS, so the
        // repo root is canonicalized the same way (then de-verbatim'd, since Node
        // never yields `\\?\`). Getting this wrong does not error — it silently
        // makes every key an absolute path.
        let cwd = crate::commit_attribution::strip_verbatim(
            &fs::canonicalize(root.path()).unwrap().to_string_lossy(),
        );
        crate::commit_attribution::set_tracker(Some(crate::commit_attribution::Tracker::new(
            "cli",
            &cwd,
            crate::commit_attribution::platform_sep(),
        )));

        // --- Write on a file that does not exist: a CREATION (`:439`).
        execute(
            &mut session,
            "Write",
            &json!({"file_path": "lane-at-probe-a.ts", "content": "abc"}),
        )
        .unwrap();
        let state = tracker_state();
        let created = state
            .file_states
            .get("lane-at-probe-a.ts")
            .unwrap_or_else(|| {
                panic!(
                    "key should be \"lane-at-probe-a.ts\"; got {:?}",
                    keys_of(&state)
                )
            });
        assert_eq!(
            created.claude_contribution, 3,
            "a creation credits the whole content"
        );
        assert_eq!(
            created.content_hash,
            crate::commit_attribution::compute_content_hash("abc")
        );
        // The mtime came from a real `stat` (`getFileMtime`), not a stub clock.
        assert!(
            created.mtime > 1_600_000_000_000,
            "mtime {} is not a filesystem one",
            created.mtime
        );

        // --- Edit the same file: a MODIFICATION that ACCUMULATES (`:368-369`).
        execute(
            &mut session,
            "Edit",
            &json!({"file_path": "lane-at-probe-a.ts", "old_string": "abc", "new_string": "abd"}),
        )
        .unwrap();
        let edited = contribution_for("lane-at-probe-a.ts");
        assert_eq!(
            edited, 4,
            "3 credited by the creation + 1 by abc->abd; legacy never resets"
        );
        assert_eq!(
            tracker_state()
                .file_states
                .get("lane-at-probe-a.ts")
                .unwrap()
                .content_hash,
            crate::commit_attribution::compute_content_hash("abd")
        );

        // --- One key per file, whichever spelling the model used. Relative and
        // absolute `file_path` both resolve to the same path, and the key comes
        // from the resolved path — so no second, absolute-spelled entry appears.
        let abs = root.path().join("lane-at-probe-a.ts");
        execute(
            &mut session,
            "Edit",
            &json!({"file_path": abs.to_string_lossy(), "old_string": "abd", "new_string": "abe"}),
        )
        .unwrap();
        assert_eq!(
            keys_ending_with("lane-at-probe-a.ts"),
            vec!["lane-at-probe-a.ts".to_owned()],
            "relative and absolute input must not split one file across two keys"
        );
        assert_eq!(contribution_for("lane-at-probe-a.ts"), 5);

        // --- A read-only tool records NOTHING.
        execute(
            &mut session,
            "Read",
            &json!({"file_path": "lane-at-probe-a.ts"}),
        )
        .unwrap();
        assert_eq!(
            contribution_for("lane-at-probe-a.ts"),
            5,
            "Read must not touch attribution"
        );

        // --- A failed write records nothing (the bail precedes the tracker call).
        let err = execute(
            &mut session,
            "Edit",
            &json!({"file_path": "lane-at-probe-a.ts", "old_string": "zzz", "new_string": "q"}),
        )
        .unwrap_err();
        // Legacy's not-found sentence mentions the needle, not the parameter
        // name (`FileEditTool.ts:321`); this pin follows the message, not the
        // old port's wording.
        assert!(
            err.to_string()
                .contains("String to replace not found in file."),
            "{err}"
        );
        assert_eq!(
            contribution_for("lane-at-probe-a.ts"),
            5,
            "a rejected edit must not credit anything"
        );

        // --- A second file gets its own entry, not a shared counter.
        execute(
            &mut session,
            "Write",
            &json!({"file_path": "lane-at-probe-b.ts", "content": "xy"}),
        )
        .unwrap();
        assert_eq!(contribution_for("lane-at-probe-b.ts"), 2);
        assert_eq!(contribution_for("lane-at-probe-a.ts"), 5);

        // Leave the slot empty for any later test that assumes no tracker.
        crate::commit_attribution::set_tracker(None);
    }

    fn tracker_state() -> crate::commit_attribution::AttributionState {
        crate::commit_attribution::tracker()
            .expect("the tracker is installed by this test")
            .state
    }

    fn keys_of(state: &crate::commit_attribution::AttributionState) -> Vec<String> {
        state.file_states.keys().cloned().collect()
    }

    fn contribution_for(key: &str) -> i64 {
        tracker_state()
            .file_states
            .get(key)
            .unwrap_or_else(|| panic!("no attribution entry for {key:?}"))
            .claude_contribution
    }

    fn keys_ending_with(suffix: &str) -> Vec<String> {
        let mut keys: Vec<String> = keys_of(&tracker_state())
            .into_iter()
            .filter(|k| k.ends_with(suffix))
            .collect();
        keys.sort();
        keys
    }

    // -- Read's image dispatch ---------------------------------------------
    //
    // Before this increment, `execute_with_cancel` had no image arm at all: a
    // `.png` fell to `Workspace::read_utf8`, whose `fs::read_to_string` fails on
    // the IEND chunk's bytes, so `Read` returned `Read requires UTF-8 text` for
    // every real image.
    //
    // PREME CORRECTION, measured with these tests, and it changes the brief's
    // framing. The wave brief says the binary "advertises a capability to the
    // model that it does not deliver", citing [`READ_DESCRIPTION`] `:197` ("This
    // tool allows Claude Code to read images"). The constant is real and the
    // sentence is in it, but the constant has NO PRODUCTION CONSUMER:
    // `grep -rn READ_DESCRIPTION rust/` returns only its own `pub const`,
    // doc-comment references, and tests in this file that keep it equal to the
    // captured legacy bytes. What the request builder actually sends is the
    // literal `"Read a UTF-8 file under the workspace"` at
    // `tools/mod.rs:794`, forwarded by `providers.rs:220` — pinned by
    // `tests/read_image_fixture.rs::the_advertised_read_description_is_the_short_string_and_read_description_is_unwired`.
    // So the model was never promised images by this build; the advertised text
    // UNDER-claims against legacy, whose `prompt()` (`src/utils/api.ts:172` ->
    // `renderPromptTemplate`, `src/tools/FileReadTool/prompt.ts:35`) does contain
    // the image bullet. That is a different gap, in `tools/mod.rs`, which WAVE.md
    // gives to no lane — see the note on [`READ_DESCRIPTION`].
    //
    // The missing-capability half of the brief IS real and is what this section
    // fixes: no image path existed at all. And the divergence now runs the other
    // way in one respect: "Read a UTF-8 file under the workspace" was accurate
    // before this arm and omits a capability the executor now has.
    //
    // These tests drive the SAME `execute` entry point the tool dispatcher uses,
    // so deleting the arm turns them red — they are not
    // call-the-helper-directly tests.
    //
    // MEASURED, not asserted-from-hope. With the dispatch reduced to
    // `if false && IMAGE_EXTENSIONS.contains(&extension.as_str())` (arm present,
    // unreachable), `cargo test --bin codeness -- tools::file_tools` went
    // "30 passed; 8 failed". The 8 break down as 7 of this section's image tests
    // plus 1 pre-existing test this lane had to update:
    //   an_image_read_records_no_text_snapshot
    //   every_advertised_image_extension_reaches_the_image_arm
    //   image_dispatch_bypasses_the_text_size_cap_legacy_says_images_ignore
    //   read_description_keeps_the_image_bullet_and_the_dispatch_backs_it
    //   the_image_error_path_carries_legacys_exact_empty_file_message
    //   a_resized_png_read_reports_legacys_coordinate_note
    //   execute_reads_a_png_and_reports_what_was_decoded
    //   utf8_media_fallback_does_not_invent_supported_media_read_state_or_triggers
    // The same mutation took `tests/read_image_fixture.rs` to "1 passed; 2 failed"
    // (both CLI-level image tests) and
    // `tests/conditional_instruction_fixture.rs` to "8 passed; 1 failed". The
    // mutation was then reverted and `git status --porcelain` printed nothing
    // against the committed tree, so the source above is the unmutated source the
    // numbers describe. (The fixture figures are for the 4-test form of
    // `tests/read_image_fixture.rs`; when that file had 3 tests the same mutation
    // gave "1 passed; 2 failed", and the added test
    // `the_resample_decision_is_visible_on_the_wire_for_a_png_a_jpeg_and_an_
    // oversize_image` is now the third red.)

    /// The 8x8 PNG captured against legacy, checked in at
    /// `tests/golden/read_image_oracle_tiny.png`. 163 bytes, and not valid UTF-8
    /// (which is the point: it is what the text path choked on).
    fn oracle_png_bytes() -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/read_image_oracle_tiny.png");
        fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    #[test]
    fn read_utf8_rejects_the_image_bytes_the_dispatch_now_accepts() {
        // The BEFORE half of the change, pinned rather than narrated: this is the
        // exact call the old code made, and the exact failure it produced. If
        // this ever stops erroring, the image arm is not the thing that changed
        // the outcome and the claim above is stale.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("probe.png");
        fs::write(&path, oracle_png_bytes()).unwrap();
        let error = Workspace::read_utf8(&path, FILE_LIMIT_BYTES, "Read")
            .expect_err("a PNG is not UTF-8 text");
        assert!(
            error.to_string().contains("Read requires UTF-8 text"),
            "unexpected failure: {error}"
        );
    }

    #[test]
    fn execute_reads_a_png_and_reports_what_was_decoded() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("pic.png"), oracle_png_bytes()).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(&mut workspace, "Read", &json!({"file_path": "pic.png"}))
            .expect("the image arm produces a result");
        // Only the disclosure line: legacy's `createImageMetadataText` returns
        // `null` for an UNresized image with no source path, measured —
        //   createImageMetadataText({8,8,8,8})            -> null
        //   createImageMetadataText({4000,10,2000,5})      -> "[Image: original …]"
        // so a passthrough 8x8 read has no metadata text to project.
        assert_eq!(output, IMAGE_BLOCK_SENT_NOTE, "unexpected output: {output}");
        assert!(!output.contains("requires UTF-8"), "{output}");
    }

    #[test]
    fn a_resized_png_read_reports_legacys_coordinate_note_separately() {
        // The other side of that pair: over-size means resized means a real
        // `[Image: …]` line, and it must be legacy's exact text because the
        // model uses the factor to map click coordinates. It arrives through the
        // side channel, NOT in the result text — legacy sends it as its own
        // `isMeta` user turn (`FileReadTool.ts:879-890`), so a note in `output`
        // would reach the model twice.
        use image::ImageEncoder;
        let root = tempfile::tempdir().unwrap();
        let image = image::RgbaImage::from_fn(4000, 10, |x, _| {
            image::Rgba([x as u8, (x / 7) as u8, 200, 255])
        });
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(image.as_raw(), 4000, 10, image::ExtendedColorType::Rgba8)
            .expect("encode");
        fs::write(root.path().join("strip.png"), &bytes).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let mut blocks = None;
        let mut notes = Vec::new();
        let output = execute_capturing_blocks(
            &mut workspace,
            "Read",
            &json!({"file_path": "strip.png"}),
            &|| false,
            &mut blocks,
            &mut notes,
        )
        .expect("a 4000px strip is readable");
        assert_eq!(notes.len(), 1, "one image read, one meta note: {notes:?}");
        assert_eq!(
            notes[0].len(),
            1,
            "the coordinate note is its own one-text-block message: {notes:?}"
        );
        let crate::api::ContentBlock::Text(note) = &notes[0][0] else {
            panic!("the coordinate note message is one text block: {notes:?}");
        };
        assert_eq!(
            note,
            "[Image: original 4000x10, displayed at 2000x5. Multiply coordinates by 2.00 to map to original image.]"
        );
        assert_eq!(output, IMAGE_BLOCK_SENT_NOTE, "unexpected output: {output}");
        assert!(!output.contains("[Image: original"), "{output}");
        assert_eq!(blocks.map(|b| b.len()), Some(1));
    }

    #[test]
    fn image_dispatch_bypasses_the_text_size_cap_legacy_says_images_ignore() {
        // `FileReadTool.ts:867-868`: "Images have their own size limits (token
        // budget + compression) — don't apply the text maxSizeBytes cap." Here
        // the text cap is `FILE_LIMIT_BYTES` (1 MiB), enforced inside
        // `Workspace::read_utf8`. So a PNG larger than that must still be read:
        // the image arm runs before `read_utf8` and never reaches it.
        use image::ImageEncoder;
        let root = tempfile::tempdir().unwrap();
        let big = {
            // Deterministic noise, because noise is what makes a PNG stop
            // compressing and therefore what gets the file over 1 MiB.
            let mut state = 0x9E37_79B9u32;
            let image = image::RgbaImage::from_fn(700, 700, |_, _| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let value = state >> 8;
                image::Rgba([value as u8, (value >> 8) as u8, (value >> 16) as u8, 255])
            });
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(
                    image.as_raw(),
                    image.width(),
                    image.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .expect("encode");
            assert!(
                bytes.len() > FILE_LIMIT_BYTES as usize,
                "fixture must exceed the text cap to prove the bypass, got {}",
                bytes.len()
            );
            bytes
        };
        fs::write(root.path().join("big.png"), &big).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(&mut workspace, "Read", &json!({"file_path": "big.png"}))
            .unwrap_or_else(|error| panic!("a {}-byte PNG must be read, got {error}", big.len()));
        assert!(output.contains(IMAGE_BLOCK_SENT_NOTE), "{output}");
        // And the same bytes under a text extension DO hit the cap, so the
        // bypass is the image arm's, not a lifted limit. The sentence is now
        // legacy's `FileTooLargeError` (`readFileInRange.ts:57-67`), which is
        // what a no-limit text read over `maxSizeBytes` throws; the image arm
        // still never reaches it.
        fs::write(root.path().join("big.txt"), &big).unwrap();
        let text = execute(&mut workspace, "Read", &json!({"file_path": "big.txt"}));
        let error = text.expect_err("the text path must still enforce the cap");
        assert!(
            error
                .to_string()
                .contains("exceeds maximum allowed size (1MB)"),
            "unexpected: {error}"
        );
    }

    #[test]
    fn an_image_read_records_no_text_snapshot() {
        // Legacy sets `readFileState` only on the text (`:1032-1037`) and
        // notebook (`:842-847`) arms. An image read must not seed a content
        // snapshot, or Edit could later compare a PNG against a decoded string.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("pic.png");
        fs::write(&path, oracle_png_bytes()).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        execute(&mut workspace, "Read", &json!({"file_path": "pic.png"})).unwrap();
        assert_eq!(
            workspace.snapshot(&path),
            None,
            "no text snapshot for an image"
        );
        assert!(
            workspace.drain_instruction_read_targets().is_empty(),
            "the image arm enqueues nothing (see the note in the dispatch about \
             nestedMemoryAttachmentTriggers, which is a separate subsystem)"
        );
    }

    #[test]
    fn every_advertised_image_extension_reaches_the_image_arm() {
        // `IMAGE_EXTENSIONS` is `png|jpg|jpeg|gif|webp` (`FileReadTool.ts:188`).
        // The gate is by extension, so each must route to the producer; an empty
        // file makes the producer throw, and which error comes back identifies
        // the arm that ran. A `.txt` gets the text error instead.
        let root = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        for extension in IMAGE_EXTENSIONS {
            let name = format!("zero.{extension}");
            fs::write(root.path().join(&name), []).unwrap();
            let error = execute(&mut workspace, "Read", &json!({"file_path": &name}))
                .expect_err("an empty image cannot be produced");
            assert!(
                error.to_string().starts_with("Image file is empty: "),
                ".{extension} did not reach the image arm: {error}"
            );
        }
        // `svg` is deliberately NOT in the set even though `validateInput`
        // excludes it from the binary rejection separately (`:471-482`), so an
        // .svg is read as text here — matching legacy's dispatch.
        assert!(!IMAGE_EXTENSIONS.contains(&"svg"));
        assert!(!IMAGE_EXTENSIONS.contains(&"bmp"));
        assert_eq!(IMAGE_EXTENSIONS, ["png", "jpg", "jpeg", "gif", "webp"]);
    }

    #[test]
    fn the_image_error_path_carries_legacys_exact_empty_file_message() {
        // Measured: `empty_png.error` in
        // `tests/golden/read_image_legacy_oracle.jsonl` is
        // "Image file is empty: <path>" with errorName plain `Error`, and the
        // path in it is the RESOLVED one (`:869` passes `resolvedFilePath`).
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("zero.png"), []).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let error =
            execute(&mut workspace, "Read", &json!({"file_path": "zero.png"})).expect_err("empty");
        let message = error.to_string();
        assert!(
            message.starts_with("Image file is empty: "),
            "wrong shape: {message}"
        );
        assert!(message.ends_with("zero.png"), "wrong tail: {message}");
        // THE ACTUAL PARITY CLAIM. `Workspace::resolve_file` canonicalizes, which
        // on Windows yields a `\\?\`-prefixed verbatim path; legacy's
        // `expandPath` never produces that spelling, so a model-facing message
        // carrying it is a divergence. Measured before the strip was added:
        //   Image file is empty: \\?\C:\Users\Administrator\AppData\Local\Temp\…
        // The `\\?\` assertion is that measurement. The 8.3-short assertion is a
        // GUARD for the sibling defect, not a finding: this box's temp root
        // canonicalizes to full-length segments, so `ADMINI~1` did not appear and
        // that assert passes without having been provoked. It is kept because a
        // short-name config home is a known failure mode of exactly this kind of
        // comparison elsewhere in this tree.
        assert!(
            !message.contains(r"\\?\"),
            "a verbatim-path prefix is a spelling legacy cannot emit: {message}"
        );
        assert!(
            !message.contains("ADMINI~1"),
            "an 8.3-short segment is a spelling legacy cannot emit: {message}"
        );

        // And it still names the right file, so the strip did not lose the path:
        // compare against the canonicalized root, which is what resolve_file
        // starts from (the raw `tempdir()` path is the short form).
        let canonical_root = fs::canonicalize(root.path()).unwrap();
        let expected_tail = canonical_root
            .display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .to_owned();
        assert!(
            message.ends_with(&format!("{expected_tail}\\zero.png")),
            "expected the resolved path {expected_tail}\\zero.png, got {message}"
        );
    }

    #[test]
    fn image_read_max_tokens_follows_legacys_env_precedence() {
        // `limits.ts:24-33` + `:67-74`. `parseInt(x, 10)` semantics: a leading
        // integer prefix is enough, so "30000abc" is 30000; a non-numeric or
        // zero or negative value is discarded and the default stands.
        assert_eq!(
            image_read_max_tokens_from_env(None),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            image_read_max_tokens_from_env(Some("")),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            image_read_max_tokens_from_env(Some("  ")),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            image_read_max_tokens_from_env(Some("nope")),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            image_read_max_tokens_from_env(Some("0")),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            image_read_max_tokens_from_env(Some("-5")),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(image_read_max_tokens_from_env(Some("99")), 99);
        assert_eq!(image_read_max_tokens_from_env(Some("30000abc")), 30000);
        assert_eq!(image_read_max_tokens_from_env(Some(" 4 2 ")), 4);
        assert_eq!(DEFAULT_MAX_OUTPUT_TOKENS, 25000, "limits.ts:18");
    }

    #[test]
    fn read_rejects_a_slice_whose_estimate_exceeds_max_tokens() {
        // `validateContentTokens` (`FileReadTool.ts:755-772`) without the API
        // count: 110_000 ASCII bytes / 4 = 27_500 estimated tokens > 25_000,
        // so the read bails with legacy's exact sentence. The file is under
        // Read's 1 MiB byte cap, so only the token gate can fire.
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.txt"), "a".repeat(110_000)).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let error = execute(&mut workspace, "Read", &json!({"file_path": "big.txt"}))
            .expect_err("110k bytes at /4 exceeds the 25k token cap");
        assert_eq!(
            error.to_string(),
            "File content (27501 tokens) exceeds maximum allowed tokens (25000). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
        );
        // The rejected slice must not seed the read snapshot: legacy throws
        // before `readFileState.set` (`FileReadTool.ts:1030-1037`).
        assert!(!workspace.read_is_unchanged(&root.path().join("big.txt"), 1, None, false));
    }

    #[test]
    fn read_validates_the_served_slice_not_the_whole_file() {
        // The gate is on the selected range (`FileReadTool.ts:1030`): the same
        // file succeeds when `limit` shrinks the slice under the cap.
        let root = tempfile::tempdir().unwrap();
        let body = (0..5000).map(|i| format!("line{i}\n")).collect::<String>();
        fs::write(root.path().join("big.txt"), &body).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        let output = execute(
            &mut workspace,
            "Read",
            &json!({"file_path": "big.txt", "limit": 1}),
        )
        .unwrap();
        assert_eq!(output, expected_read("1\tline0"));
    }

    #[test]
    fn read_uses_the_json_bytes_per_token_ratio() {
        // `bytesPerTokenForFileType` (`tokenEstimation.ts:215-224`): json is
        // /2, so 60_000 json bytes = 30_000 > 25_000 while a .txt of the same
        // size (15_000) passes.
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.json"), "a".repeat(60_000)).unwrap();
        fs::write(root.path().join("big.txt"), "a".repeat(60_000)).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert_eq!(
            execute(&mut workspace, "Read", &json!({"file_path": "big.json"}))
                .expect_err("json /2 exceeds the cap")
                .to_string(),
            "File content (30001 tokens) exceeds maximum allowed tokens (25000). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
        );
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert!(execute(&mut workspace, "Read", &json!({"file_path": "big.txt"})).is_ok());
    }

    #[test]
    fn the_coordinate_note_is_a_separate_value_and_never_the_result_text() {
        use crate::image_resizer::{ImageDimensions, ImageReadFile};
        let file = ImageReadFile {
            base64: "iVBORw0KGgo=".to_string(),
            media_type: "image/png".to_string(),
            original_size: 163,
            dimensions: Some(ImageDimensions {
                original_width: Some(4000),
                original_height: Some(10),
                display_width: Some(2000),
                display_height: Some(5),
            }),
        };
        // The note is legacy's exact line, unadorned: it is the whole `content`
        // of the `isMeta` user message (`FileReadTool.ts:879-890`), so no
        // trailing newline and no disclosure sentence may be folded into it.
        assert_eq!(
            image_meta_note(&file).as_deref(),
            Some(
                "[Image: original 4000x10, displayed at 2000x5. Multiply coordinates by 2.00 to map to original image.]"
            )
        );
        // No dimensions -> legacy's ternary at `:879` is `null`, so no message.
        let bare = ImageReadFile {
            dimensions: None,
            ..file
        };
        assert_eq!(image_meta_note(&bare), None);
        // And the result text is the disclosure alone: a copy of the note here
        // would reach the model twice, once as text and once as its own turn.
        assert!(!IMAGE_BLOCK_SENT_NOTE.contains("[Image:"));
    }

    #[test]
    fn read_description_keeps_the_image_bullet_and_the_dispatch_backs_it() {
        // The wave brief forbids "fixing" the mismatch by deleting the promise:
        // legacy's schema makes it (`prompt.ts:39`, rendered by `prompt()` and
        // sent as the API `description` via `src/utils/api.ts:172`), so legacy
        // text wins. [`READ_DESCRIPTION`] is this port's byte-faithful copy of
        // that rendered text, and this asserts the bullet survives this
        // increment.
        //
        // Wording of the second assert matters: `READ_DESCRIPTION` is NOT what
        // the model sees today (see the premise correction at the head of this
        // test section — `tools/mod.rs:794`'s short literal is), so this is not
        // proof that an advertised claim is honoured. It is proof that the
        // legacy-text constant and the live code path have not drifted apart.
        // Fixing the actual advertised string needs the `tools/mod.rs` hunk.
        assert!(
            READ_DESCRIPTION.contains("This tool allows Claude Code to read images"),
            "the legacy sentence must not be removed to make the claim true"
        );
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("pic.png"), oracle_png_bytes()).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();
        assert!(
            execute(&mut workspace, "Read", &json!({"file_path": "pic.png"})).is_ok(),
            "the capability the legacy text describes must have a live code path"
        );
    }

    // ─── Edit semantics: the pure helpers, against measured legacy behaviour ───
    //
    // Every expectation below was produced by running the real
    // `src/tools/FileEditTool/utils.ts` under bun (`.loop/r80-tools/probe1.ts`,
    // `bun` 1.4.0) rather than transcribed from reading it, and each case is one
    // the port got wrong before this lane.

    /// `findActualString` (`utils.ts:73-93`): straight quotes in the request must
    /// match typographic quotes in the file.
    #[test]
    fn find_actual_string_bridges_curly_and_straight_quotes() {
        assert_eq!(
            find_actual_string("plain text", "text").as_deref(),
            Some("text")
        );
        assert_eq!(
            find_actual_string("it\u{2019}s a \u{201C}test\u{201D}", "it's a \"test\"").as_deref(),
            Some("it\u{2019}s a \u{201C}test\u{201D}"),
            "the ACTUAL file substring is returned, not the needle"
        );
        // The slice length is the needle's, in characters — exactly the JS
        // `substring(searchIndex, searchIndex + searchString.length)`.
        assert_eq!(
            find_actual_string("\u{201C}ab\u{201D}", "\"ab\"").as_deref(),
            Some("\u{201C}ab\u{201D}")
        );
        assert_eq!(find_actual_string("abc", "zzz"), None);
        // A needle whose normalised form is absent stays absent.
        assert_eq!(find_actual_string("abc", "\u{201C}zzz\u{201D}"), None);
    }

    /// `preserveQuoteStyle` (`utils.ts:104-136`), including the contraction rule
    /// that a naive straight-to-curly pass would break.
    #[test]
    fn preserve_quote_style_keeps_the_files_typography() {
        // No normalisation happened: the new string passes through untouched.
        assert_eq!(preserve_quote_style("plain", "plain", "\"x\""), "\"x\"");
        // Curly double quotes in the file: opening vs closing by context.
        assert_eq!(
            preserve_quote_style("\"ab\"", "\u{201C}ab\u{201D}", "\"new value\""),
            "\u{201C}new value\u{201D}"
        );
        // Curly single quotes: an apostrophe between letters is a RIGHT quote,
        // and a quote after a space is a LEFT one.
        assert_eq!(
            preserve_quote_style("'ab'", "\u{2018}ab\u{2019}", "'don't stop'"),
            "\u{2018}don\u{2019}t stop\u{2019}"
        );
        // No curly quotes in the matched text: nothing to preserve.
        assert_eq!(preserve_quote_style("ab", "ab", "'x'"), "'x'");
    }

    /// `applyEditToFile` (`utils.ts:206-228`): the empty-replacement branch also
    /// removes the line's newline when the whole line is being erased.
    #[test]
    fn erasing_a_line_also_erases_its_newline() {
        // Measured `delete-line-with-newline`: `"l1\nl2\nl3\n"` - `"l2\n"` -> `""`.
        assert_eq!(
            apply_edit_to_file("l1\nl2\nl3\n", "l2\n", "", false),
            "l1\nl3\n"
        );
        // Measured `delete-last-line-no-trailing-nl` and
        // `delete-last-line-trailing-nl`: both yield `"l1\n"`. The second is the
        // newline-collapsing branch — a plain `replacen` leaves `"l1\n\n"`.
        assert_eq!(apply_edit_to_file("l1\nl2", "l2", "", false), "l1\n");
        assert_eq!(apply_edit_to_file("l1\nl2\n", "l2", "", false), "l1\n");
        // Measured `multi-replace-all` / `multi-no-replace-all`.
        assert_eq!(apply_edit_to_file("x x", "x", "y", false), "y x");
        assert_eq!(apply_edit_to_file("x x", "x", "y", true), "y y");
        // A non-empty replacement never takes the newline branch.
        assert_eq!(
            apply_edit_to_file("l1\nl2\n", "l2\n", "L2\n", false),
            "l1\nL2\n"
        );
    }

    /// `detectLineEndingsForString` (`fileRead.ts:51-66`) and the write half of
    /// `writeTextContent` (`file.ts:84-98`): the majority ending decides, and a
    /// CRLF document gets CRLF on every line — including lines the edit did not
    /// touch, and a `new_string` that already carried CRLF.
    #[test]
    fn line_endings_are_detected_by_majority_and_reapplied_to_the_whole_document() {
        assert_eq!(detect_line_endings("a\r\nb\r\n"), LineEndings::Crlf);
        assert_eq!(detect_line_endings("a\nb\n"), LineEndings::Lf);
        // One stray CRLF in an LF file does NOT flip the whole file to CRLF
        // (`crlfCount > lfCount` is strict).
        assert_eq!(detect_line_endings("a\nb\nc\r\nd\n"), LineEndings::Lf);
        assert_eq!(detect_line_endings(""), LineEndings::Lf);

        assert_eq!(
            apply_line_endings("a\nb", LineEndings::Crlf),
            "a\r\nb",
            "every line gets CRLF, not just the edited one"
        );
        assert_eq!(
            apply_line_endings("a\r\nb", LineEndings::Crlf),
            "a\r\nb",
            "an already-CRLF document must not become CR CR LF"
        );
        assert_eq!(
            apply_line_endings("a\r\nb", LineEndings::Lf),
            "a\r\nb",
            "LF output is verbatim: `writeTextContent` only rewrites for CRLF"
        );
        // The normalisation the reader performs before any match.
        assert_eq!(normalize_line_endings("a\r\nb\r\n"), "a\nb\n");
    }

    /// `normalizeQuotes` (`utils.ts:31-37`) — all four typographic quotes.
    #[test]
    fn normalize_quotes_folds_every_curly_quote() {
        assert_eq!(
            normalize_quotes("\u{2018}a\u{2019} \u{201C}b\u{201D}"),
            "'a' \"b\""
        );
        assert_eq!(
            normalize_quotes("plain 'straight' \"quotes\""),
            "plain 'straight' \"quotes\""
        );
    }

    /// The reader/writer pair: a UTF-16LE file is edited as text and written back
    /// as UTF-16LE, and a CRLF file's endings survive the round trip. Without the
    /// encoder this is the corruption case — the decoded text would land on disk
    /// as UTF-8 and double the byte count of every ASCII character.
    #[test]
    fn editable_files_round_trip_their_encoding_and_endings() {
        // `crate::test_support::tempdir`, not `tempfile::tempdir`: on this host
        // `%TEMP%` is refused for every test in this crate (see
        // `rust/test_support.rs`), so the bare helper fails here before the
        // assertions can run.
        let root = crate::test_support::tempdir();

        let utf16 = root.path().join("utf16.txt");
        let body: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain("one\r\ntwo\r\n".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        fs::write(&utf16, &body).unwrap();
        let file = read_editable_file(&utf16).unwrap();
        assert_eq!(file.encoding, FileEncoding::Utf16Le);
        assert_eq!(file.endings, LineEndings::Crlf);
        // The BOM decodes to U+FEFF and STAYS in the content: Node's
        // `buffer.toString('utf16le')` does not strip it (`fileRead.ts:88`), so
        // legacy's `content` carries it too and an edit sees it as text. Writing
        // it back re-emits the same two bytes, so the round trip is lossless.
        assert_eq!(
            file.content, "\u{feff}one\ntwo\n",
            "matching happens in LF space; only `\\r\\n` is rewritten"
        );
        let edited = apply_line_endings("\u{feff}one\nTWO\n", file.endings);
        write_editable_file(&utf16, &edited, file.encoding).unwrap();
        let bytes = fs::read(&utf16).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xfe], "the BOM must survive");
        // — and it survives *because* the decoder kept U+FEFF in the content:
        // UTF-16LE `FF FE` IS the little-endian encoding of U+FEFF, so encoding
        // the decoded text reproduces the marker as an ordinary code unit. The
        // remaining units therefore start at "one", not at a second BOM. This is
        // the byte-level proof that the round trip is lossless — had the decoder
        // stripped the BOM, the file would come back two bytes shorter.
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "one\r\nTWO\r\n");
        assert_eq!(bytes.len(), 2 + "one\r\nTWO\r\n".encode_utf16().count() * 2);

        // A UTF-8 file with a BOM stays UTF-8 (`detectEncodingForResolvedPath`
        // returns 'utf8' for EF BB BF, `fileRead.ts:37-44`).
        let utf8 = root.path().join("bom.txt");
        fs::write(&utf8, b"\xef\xbb\xbfhi").unwrap();
        let file = read_editable_file(&utf8).unwrap();
        assert_eq!(file.encoding, FileEncoding::Utf8);
        assert_eq!(file.content, "\u{feff}hi");
        // A file that is not text at all is refused rather than mangled.
        let binary = root.path().join("raw.bin");
        fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(
            read_editable_file(&binary).is_err(),
            "an odd-length UTF-16 candidate must not be silently truncated"
        );
    }

    /// UTF-16BE is readable *and* editable, and the edit keeps the file
    /// big-endian.
    ///
    /// Before this pair was unified, `Workspace::read_utf8` decoded `FE FF`
    /// (Read succeeded) while `read_editable_file` saw only `FF FE` and forced
    /// UTF-8, so Edit/Write of the same file failed with
    /// "write requires UTF-8 text: … is not valid UTF-8". The end-to-end Read ->
    /// Edit flow is the assertion that matters: each half can pass alone while
    /// disagreeing about the file's encoding.
    #[test]
    fn utf16be_files_are_read_and_edited_and_stay_big_endian() {
        let root = crate::test_support::tempdir();
        let path = root.path().join("big-endian.txt");
        let big_endian = |text: &str| {
            [0xfe, 0xff]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
                .collect::<Vec<u8>>()
        };
        // CRLF too, so the test also proves the endings survive a BE round trip.
        fs::write(&path, big_endian("alpha\r\nbeta\r\n")).unwrap();
        let mut workspace = Workspace::new(root.path(), &[]).unwrap();

        let read = execute(
            &mut workspace,
            "Read",
            &json!({"file_path":"big-endian.txt"}),
        )
        .unwrap();
        assert!(read.contains("alpha"), "{read}");
        assert!(read.contains("beta"), "{read}");
        assert!(
            !read.contains('\u{fffd}'),
            "replacement characters mean the bytes were decoded as UTF-8: {read:?}"
        );

        execute(
            &mut workspace,
            "Edit",
            &json!({"file_path":"big-endian.txt","old_string":"beta","new_string":"BETA"}),
        )
        .unwrap();

        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            &bytes[..2],
            &[0xfe, 0xff],
            "the file must still begin with the UTF-16BE BOM, not become UTF-8"
        );
        // Same proof as the LE test: the decoder kept U+FEFF in the content, so
        // encoding the edited text reproduces the marker as an ordinary unit and
        // the units after the BOM start at "alpha".
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(
            String::from_utf16(&units).unwrap(),
            "alpha\r\nBETA\r\n",
            "content and CRLF endings must round-trip in big-endian"
        );
    }
}
