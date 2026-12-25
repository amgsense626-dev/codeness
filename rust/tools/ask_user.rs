//! AskUserQuestion: present multiple-choice questions and collect answers.
//!
//! Ported from `src/tools/AskUserQuestionTool/AskUserQuestionTool.tsx`. In the
//! legacy code the answers arrive through the permission component; here they
//! come either from the tool input (`answers`, the SDK/CCR path) or from an
//! installed [`QuestionResponder`]. With neither, the tool reports that no
//! answer source is configured rather than silently returning empty answers.
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

pub const ASK_USER_QUESTION_TOOL_NAME: &str = "AskUserQuestion";
/// `ASK_USER_QUESTION_TOOL_CHIP_WIDTH`.
pub const ASK_USER_QUESTION_TOOL_CHIP_WIDTH: usize = 12;

/// Legacy's `AskUserQuestionTool.prompt()` output for the **no-preview-format**
/// configuration, verbatim (`ASK_USER_QUESTION_TOOL_PROMPT`,
/// `src/tools/AskUserQuestionTool/prompt.ts:32-44`).
///
/// Measured: `bun .tmp-r50l8-capture.ts` → `.tmp-vim-probe/r50-l8/askuser.txt`,
/// **1074 chars = 1074 bytes** (pure ASCII), sha256
/// `d13afb721c6aaa5d79a0d10fc4e1c05a2271914f12572b3ecbbd67d5af79af09`, 13 lines,
/// trailing newline.
///
/// ## The `3` of `Plan mode note` — a dynamic tail this lane investigated, not pasted
///
/// `prompt()` is dynamic: it reads `getQuestionPreviewFormat()`
/// (`AskUserQuestionTool.tsx:117-125`) and returns
///
/// ```ts
/// format === undefined ? BASE : BASE + PREVIEW_FEATURE_PROMPT[format]
/// ```
///
/// so there are THREE wire variants, all three measured with
/// `.tmp-r50l8-askuser.ts` (see [`ASK_USER_MARKDOWN_SUFFIX`] /
/// [`ASK_USER_HTML_SUFFIX`]):
///
/// | format | bytes | sha256 |
/// |---|---|---|
/// | `undefined` (this constant) | 1074 | `d13afb721c6aaa5d…` |
/// | `markdown` | 1763 | `087c9167ab5cff16…` |
/// | `html` | 1669 | `94176e75ecb1ae53…` |
///
/// Resolution is client-type dependent (`main.tsx:841-849`): the env value wins
/// when it is exactly `markdown`/`html`; otherwise an **interactive CLI** client
/// (`cli`) falls back to `markdown`, while an **SDK** client keeps the initial
/// `undefined` and receives this 1074-byte base text. `-p` is an SDK client:
/// `initializeEntrypoint` (`main.tsx:517-544`, called at `:821`) stamps
/// `CLAUDE_CODE_ENTRYPOINT=sdk-cli` for every non-interactive run. So the
/// headless wire description is this constant, and the 1763-byte markdown
/// variant is the interactive-CLI arm ([`PreviewFormat::for_session`] resolves
/// both; [`definition`] uses the session verdict stamped by the tool-table
/// assembly).
///
/// The responder that makes the promise true is
/// `crate::tty::question_dialog`'s terminal dialog, installed by
/// `ToolRegistry::discover` for interactive sessions only
/// (`rust/main.rs:6483-6495`). It renders one question at a time with its
/// options, an automatic "Other" text-entry row, a submit view, and the focused
/// option's preview. Legacy validates only HTML previews
/// ([`validate_html_preview`]); both formats are then passed through
/// `applyMarkdown` in `PreviewBox.tsx:103`. The Rust dialog has no markdown/ANSI
/// renderer in its layer, so preview content is shown verbatim as text (line
/// breaks preserved, long lines clipped) — styling is the divergence, the
/// content and the pane are not. A non-interactive run still has no answer
/// surface, so [`execute`] keeps bailing "AskUserQuestion requires an
/// interactive answer source…" there.
///
/// ## Claim-vs-behaviour for the base text
///
/// * *"ask the user questions during execution"*, *"Gather user preferences"*,
///   *"Clarify ambiguous instructions"*, *"Get decisions on implementation
///   choices"*, *"Offer choices"* — **WIRED on the interactive path**: the TUI
///   installs a [`QuestionResponder`] backed by the terminal dialog; a `-p`
///   run installs none and still bails, which is the same text legacy's
///   headless path cannot answer either.
/// * *"Users will always be able to select "Other" to provide custom text input"*
///   — the dialog's last row is an "Other" text field (`__other__` in legacy's
///   `QuestionView.tsx:206-221`), and its text becomes the answer (single
///   select) or the final comma-separated part (multiSelect), plus the
///   question's `notes` annotation.
/// * *"Use multiSelect: true to allow multiple answers"* — PASS structurally:
///   [`PreviewFormat`] is orthogonal and `parse_questions` enforces 1-4 questions
///   and 2-4 options; `multiSelect` is carried on [`Question`].
/// * *"If you recommend a specific option, make that the first option … add
///   "(Recommended)""* — pure advice; the option order is preserved verbatim by
///   [`execute`], which is all the sentence depends on.
/// * The `Plan mode note` paragraph names `ExitPlanMode` (legacy interpolates
///   `EXIT_PLAN_MODE_TOOL_NAME`, which resolves to the literal
///   `"ExitPlanMode"`, so the captured bytes ARE the resolved text — no
///   interpolation survives in the constant). Rust advertises `ExitPlanMode` as a
///   sibling tool, so the cross-reference is sound.
pub const ASK_USER_QUESTION_PROMPT: &str = r#"Use this tool when you need to ask the user questions during execution. This allows you to:
1. Gather user preferences or requirements
2. Clarify ambiguous instructions
3. Get decisions on implementation choices as you work
4. Offer choices to the user about what direction to take.

Usage notes:
- Users will always be able to select "Other" to provide custom text input
- Use multiSelect: true to allow multiple answers to be selected for a question
- If you recommend a specific option, make that the first option in the list and add "(Recommended)" at the end of the label

Plan mode note: In plan mode, use this tool to clarify requirements or choose between approaches BEFORE finalizing your plan. Do NOT use this tool to ask "Is my plan ready?" or "Should I proceed?" - use ExitPlanMode for plan approval. IMPORTANT: Do not reference "the plan" in your questions (e.g., "Do you have feedback about the plan?", "Does the plan look good?") because the user cannot see the plan in the UI until you call ExitPlanMode. If you need plan approval, use ExitPlanMode instead.
"#;

/// The `markdown` tail legacy appends to [`ASK_USER_QUESTION_PROMPT`]
/// (`PREVIEW_FEATURE_PROMPT.markdown`, `prompt.ts:10-24`). Measured 689 chars =
/// 689 bytes, ASCII, and it opens with a newline (so
/// `ASK_USER_QUESTION_PROMPT + this` is exactly the 1763-byte CLI wire text).
pub const ASK_USER_MARKDOWN_SUFFIX: &str = r#"
Preview feature:
Use the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:
- ASCII mockups of UI layouts or components
- Code snippets showing different implementations
- Diagram variations
- Configuration examples

Preview content is rendered as markdown in a monospace box. Multi-line text with newlines is supported. When any option has a preview, the UI switches to a side-by-side layout with a vertical option list on the left and preview on the right. Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).
"#;

/// The `html` tail (`PREVIEW_FEATURE_PROMPT.html`). Measured **593 chars = 595
/// bytes** because of one U+2014 em dash in "no `<html>`/`<body>` wrapper, no
/// `<script>` or `<style>` tags — use inline style attributes instead"; the byte
/// and char counts are asserted apart in
/// [`ask_user_description_matches_legacy_for_every_preview_format`] so an
/// ASCII-hyphen substitution cannot pass.
pub const ASK_USER_HTML_SUFFIX: &str = r#"
Preview feature:
Use the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:
- HTML mockups of UI layouts or components
- Formatted code snippets showing different implementations
- Visual comparisons or diagrams

Preview content must be a self-contained HTML fragment (no <html>/<body> wrapper, no <script> or <style> tags — use inline style attributes instead). Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).
"#;

/// Legacy's `prompt()` resolution for a given [`PreviewFormat`]
/// (`src/tools/AskUserQuestionTool/AskUserQuestionTool.tsx:117-125`): the bare
/// base for `None` (legacy's `undefined`) and otherwise the base with that
/// format's tail appended. [`definition_for`] is the production caller and the
/// [`PreviewFormat`] it is handed is the session cell's
/// ([`PreviewFormat::for_session_cell`]), never a fixed arm — so the `-p` and
/// `mcp serve` cells advertise the 1074-byte base and the interactive TUI the
/// 1763-byte markdown text.
pub fn ask_user_description_for(format: PreviewFormat) -> String {
    match format {
        PreviewFormat::None => ASK_USER_QUESTION_PROMPT.to_owned(),
        PreviewFormat::Markdown => format!("{ASK_USER_QUESTION_PROMPT}{ASK_USER_MARKDOWN_SUFFIX}"),
        PreviewFormat::Html => format!("{ASK_USER_QUESTION_PROMPT}{ASK_USER_HTML_SUFFIX}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Annotation {
    pub preview: Option<String>,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionAnswers {
    /// Question text -> answer string (multi-select answers are comma-separated).
    pub answers: Vec<(String, String)>,
    pub annotations: Vec<(String, Annotation)>,
}

/// Supplies answers for a set of questions.
pub trait QuestionResponder: Send + Sync {
    fn answer(&self, questions: &[Question]) -> Result<QuestionAnswers>;
}

/// The env var legacy reads once at startup (`src/main.tsx:841`).
pub const QUESTION_PREVIEW_FORMAT_ENV: &str = "CLAUDE_CODE_QUESTION_PREVIEW_FORMAT";

/// The entrypoint legacy stamps for `mcp serve` (`src/main.tsx:526-528`), and
/// the one this build's `entrypoint_for` returns for the same argv
/// (`rust/main.rs:11201-11208`). The advertised table's cell switch reads it.
pub const MCP_SERVE_ENTRYPOINT: &str = "mcp";

/// `CLAUDE_CODE_ENTRYPOINT`, the variable legacy's `initializeEntrypoint`
/// writes (`src/main.tsx:517-544`).
const ENTRYPOINT_ENV: &str = "CLAUDE_CODE_ENTRYPOINT";

/// Whether option previews are validated as HTML fragments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewFormat {
    None,
    Markdown,
    Html,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PreviewFormat {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw {
            None => Ok(Self::None),
            Some("markdown") => Ok(Self::Markdown),
            Some("html") => Ok(Self::Html),
            Some(other) => bail!("unknown question preview format: {other}"),
        }
    }

    /// Legacy's startup resolution (`src/main.tsx:841-849`): the env value wins
    /// when it is exactly `markdown` or `html`; anything else — unset, empty, or
    /// an unrecognised string — is ignored, and a CLI session falls back to
    /// `markdown`. The fallback is expressed through [`Self::parse`] so the two
    /// spellings of the accepted values can never drift, and an unparsable
    /// value is treated the way legacy treats it (ignored, not fatal).
    ///
    /// This port models no SDK/desktop/remote client type, so the CLI branch is
    /// the only one it can take; the `None` arm of [`Self::parse`] is therefore
    /// only reachable by callers that ask for it directly (tests, `-p` callers
    /// that deliberately want no preview guidance).
    pub fn resolve_cli(raw: Option<&str>) -> Self {
        match raw {
            Some(raw) => Self::parse(Some(raw)).unwrap_or(Self::Markdown),
            None => Self::Markdown,
        }
    }

    /// [`Self::resolve_cli`] over the live process environment.
    pub fn for_cli_session() -> Self {
        Self::resolve_cli(std::env::var(QUESTION_PREVIEW_FORMAT_ENV).ok().as_deref())
    }

    /// Legacy's startup resolution for THIS process's client type
    /// (`src/main.tsx:836-849`): an env value of exactly `markdown` or `html`
    /// wins; otherwise every non-SDK client falls back to `markdown` and an
    /// `sdk-*` client keeps the initial `undefined` (the bare base prompt).
    ///
    /// The distinction matters on the wire: `-p` runs legacy's
    /// `initializeEntrypoint`, which stamps `CLAUDE_CODE_ENTRYPOINT=sdk-cli`
    /// (`src/main.tsx:517-544`, called from `:821`), so a `-p` run advertises
    /// the 1074-byte base prompt, not the 1763-byte markdown arm. An
    /// interactive CLI keeps entrypoint `cli` and gets the markdown arm.
    pub fn for_session() -> Self {
        let explicit = std::env::var(QUESTION_PREVIEW_FORMAT_ENV).ok();
        let entrypoint = std::env::var(ENTRYPOINT_ENV).ok();
        Self::for_session_cell(explicit.as_deref(), entrypoint.as_deref())
    }

    /// [`Self::for_session`] with both environment inputs named, so the cell
    /// switch is testable without mutating the process environment (the unit
    /// tests share one environment; a test that set
    /// `CLAUDE_CODE_ENTRYPOINT` would race the advertised text).
    ///
    /// Legacy's three inputs, in its own order:
    ///
    /// 1. `CLAUDE_CODE_QUESTION_PREVIEW_FORMAT` of exactly `markdown`/`html`
    ///    outranks everything (`src/main.tsx:841-843`).
    /// 2. `mcp serve` — entrypoint `mcp`, stamped at `src/main.tsx:526-528` and
    ///    by this build's `entrypoint_for` (`rust/main.rs:11201-11208`) — is
    ///    the MCP server's tool face, not a preview surface: legacy builds that
    ///    tool context with `isNonInteractiveSession: true`
    ///    (`src/entrypoints/mcp.ts:121`) and answers `tools/list` with
    ///    `await tool.prompt(...)` (`src/entrypoints/mcp.ts:85`). It therefore
    ///    belongs with the headless `undefined` cell — the 1074-byte base arm.
    /// 3. Otherwise legacy's `clientType` switch (`src/main.tsx:844-848`):
    ///    `sdk-*` / `claude-desktop` / `local-agent` / `remote` keep
    ///    `undefined`, every other client (the interactive `cli`) defaults to
    ///    `markdown`.
    ///
    /// Step 2 is the one place this port follows legacy's *non-interactive*
    /// reading of the serve cell rather than its literal `clientType` string
    /// (`mcp` is not one of the mapped spellings, so legacy's `clientType` for
    /// it is plain `cli`): the serve cell renders no options at all, so
    /// advertising preview guidance to it is the divergence
    /// `docs/rust-rewrite/fast100/TOOL_DESC_PARITY.md:16` / `:189` records.
    /// Both arms are pinned byte-for-byte in
    /// `tests::both_advertised_arms_are_byte_exact_for_their_cell`.
    pub fn for_session_cell(explicit: Option<&str>, entrypoint: Option<&str>) -> Self {
        match explicit {
            Some("markdown") => return Self::Markdown,
            Some("html") => return Self::Html,
            _ => {}
        }
        if entrypoint == Some(MCP_SERVE_ENTRYPOINT) {
            return Self::None;
        }
        let client_type = client_type_for(entrypoint);
        if client_type.starts_with("sdk-")
            || matches!(
                client_type.as_str(),
                "claude-desktop" | "local-agent" | "remote"
            )
        {
            Self::None
        } else {
            Self::Markdown
        }
    }
}

/// Legacy's `clientType` derivation (`src/main.tsx:812-839`) for a process that
/// already ran `initializeEntrypoint`: the entrypoint is the answer, with two
/// switches that outrank it (GitHub Actions and the ingress-token remote
/// check). Values are the narrowed spellings that derivation can produce.
///
/// The entrypoint is an argument rather than an environment read so the
/// advertised arm's cell switch ([`PreviewFormat::for_session_cell`]) stays
/// testable without mutating the process environment.
fn client_type_for(entrypoint: Option<&str>) -> String {
    let truthy = |name: &str| {
        std::env::var(name)
            .is_ok_and(|value| matches!(value.to_lowercase().trim(), "1" | "true" | "yes" | "on"))
    };
    if truthy("GITHUB_ACTIONS") {
        return "github-action".to_owned();
    }
    match entrypoint {
        Some("sdk-ts") => "sdk-typescript".to_owned(),
        Some("sdk-py") => "sdk-python".to_owned(),
        Some("sdk-cli") => "sdk-cli".to_owned(),
        Some("claude-vscode") => "claude-vscode".to_owned(),
        Some("local-agent") => "local-agent".to_owned(),
        Some("claude-desktop") => "claude-desktop".to_owned(),
        Some("remote") => "remote".to_owned(),
        _ if std::env::var_os("CLAUDE_CODE_SESSION_ACCESS_TOKEN").is_some()
            || std::env::var_os("CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR").is_some() =>
        {
            "remote".to_owned()
        }
        _ => "cli".to_owned(),
    }
}

/// The process session's resolved preview format, set once by the production
/// tool-table assembly.
///
/// [`definition`] cannot call [`PreviewFormat::for_session`] directly for two
/// reasons: the unit tests share one process environment (so a test that
/// temporarily sets `CLAUDE_CODE_ENTRYPOINT` would race the advertised text),
/// and legacy resolves the format once at startup rather than per call. An
/// unset override keeps the old CLI default, which is what the in-process
/// tests pin.
static SESSION_PREVIEW_FORMAT: AtomicU8 = AtomicU8::new(0);
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PREVIEW_FORMAT_UNSET: u8 = 0;
const PREVIEW_FORMAT_NONE: u8 = 1;
const PREVIEW_FORMAT_MARKDOWN: u8 = 2;
const PREVIEW_FORMAT_HTML: u8 = 3;

/// Stores the session verdict for [`definition`]. Called by the production
/// tool-table assembly before it builds the advertised set.
pub fn set_session_preview_format(format: PreviewFormat) {
    let raw = match format {
        PreviewFormat::None => PREVIEW_FORMAT_NONE,
        PreviewFormat::Markdown => PREVIEW_FORMAT_MARKDOWN,
        PreviewFormat::Html => PREVIEW_FORMAT_HTML,
    };
    SESSION_PREVIEW_FORMAT.store(raw, Ordering::Relaxed);
}

pub(crate) fn session_preview_format() -> PreviewFormat {
    match SESSION_PREVIEW_FORMAT.load(Ordering::Relaxed) {
        PREVIEW_FORMAT_NONE => PreviewFormat::None,
        PREVIEW_FORMAT_MARKDOWN => PreviewFormat::Markdown,
        PREVIEW_FORMAT_HTML => PreviewFormat::Html,
        // No verdict stamped. This arm used to fall through to
        // `PreviewFormat::for_cli_session()`, which is the *interactive*
        // default (`markdown`) and so advertised the 1763-byte arm to the `-p`
        // and `mcp serve` cells too — the measured divergence recorded in
        // `docs/rust-rewrite/fast100/TOOL_DESC_PARITY.md:16` / `:189`
        // (`AskUserQuestion`: legacy 1074, this port 1763) and in
        // `tests/golden/fast100/legacy_wire_real.json`'s `rust_cross_check`
        // row (`delta: 689`). The fallback has to be the same cell switch the
        // stamped verdict comes from (`src/main.tsx:841-849`), so both paths
        // answer from one rule.
        _ => PreviewFormat::for_session(),
    }
}

fn parse_questions(input: &Value) -> Result<Vec<Question>> {
    let raw = input
        .get("questions")
        .and_then(Value::as_array)
        .context("tool requires array questions")?;
    if raw.is_empty() || raw.len() > 4 {
        bail!("questions must contain 1-4 questions");
    }
    let mut questions = Vec::with_capacity(raw.len());
    for (index, value) in raw.iter().enumerate() {
        let map = value
            .as_object()
            .with_context(|| format!("questions[{index}] must be an object"))?;
        let text = map
            .get("question")
            .and_then(Value::as_str)
            .with_context(|| format!("questions[{index}].question must be a string"))?;
        let header = map
            .get("header")
            .and_then(Value::as_str)
            .with_context(|| format!("questions[{index}].header must be a string"))?;
        let options_raw = map
            .get("options")
            .and_then(Value::as_array)
            .with_context(|| format!("questions[{index}].options must be an array"))?;
        if options_raw.len() < 2 || options_raw.len() > 4 {
            bail!("questions[{index}].options must contain 2-4 options");
        }
        let mut options = Vec::with_capacity(options_raw.len());
        for (option_index, option) in options_raw.iter().enumerate() {
            let option = option.as_object().with_context(|| {
                format!("questions[{index}].options[{option_index}] must be an object")
            })?;
            let label = option
                .get("label")
                .and_then(Value::as_str)
                .with_context(|| {
                    format!("questions[{index}].options[{option_index}].label must be a string")
                })?;
            let description = option
                .get("description")
                .and_then(Value::as_str)
                .with_context(|| {
                    format!(
                        "questions[{index}].options[{option_index}].description must be a string"
                    )
                })?;
            let preview = option
                .get("preview")
                .and_then(Value::as_str)
                .map(str::to_owned);
            options.push(QuestionOption {
                label: label.to_owned(),
                description: description.to_owned(),
                preview,
            });
        }
        let multi_select = map
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        questions.push(Question {
            question: text.to_owned(),
            header: header.to_owned(),
            options,
            multi_select,
        });
    }
    // UNIQUENESS_REFINE.
    let mut seen = std::collections::HashSet::new();
    for question in &questions {
        if !seen.insert(question.question.as_str()) {
            bail!(
                "Question texts must be unique, option labels must be unique within each question"
            );
        }
        let mut labels = std::collections::HashSet::new();
        for option in &question.options {
            if !labels.insert(option.label.as_str()) {
                bail!(
                    "Question texts must be unique, option labels must be unique within each question"
                );
            }
        }
    }
    Ok(questions)
}

/// `validateHtmlPreview` from the legacy tool.
pub fn validate_html_preview(preview: Option<&str>) -> Option<&'static str> {
    let preview = preview?;
    let full_document = Regex::new(r"(?i)<\s*(html|body|!doctype)\b").ok()?;
    if full_document.is_match(preview) {
        return Some(
            "preview must be an HTML fragment, not a full document (no <html>, <body>, or <!DOCTYPE>)",
        );
    }
    let executable = Regex::new(r"(?i)<\s*(script|style)\b").ok()?;
    if executable.is_match(preview) {
        return Some(
            "preview must not contain <script> or <style> tags. Use inline styles via the style attribute if needed.",
        );
    }
    let any_tag = Regex::new(r"(?i)<[a-z][^>]*>").ok()?;
    if !any_tag.is_match(preview) {
        return Some(
            "preview must contain HTML (previewFormat is set to \"html\"). Wrap content in a tag like <div> or <pre>.",
        );
    }
    None
}

fn parse_annotations(input: &Value) -> Result<Vec<(String, Annotation)>> {
    let Some(raw) = input.get("annotations") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let map = raw.as_object().context("annotations must be an object")?;
    let mut out = Vec::with_capacity(map.len());
    for (question, value) in map {
        let entry = value
            .as_object()
            .with_context(|| format!("annotations.{question} must be an object"))?;
        out.push((
            question.clone(),
            Annotation {
                preview: entry
                    .get("preview")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                notes: entry
                    .get("notes")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        ));
    }
    Ok(out)
}

fn parse_answers(input: &Value) -> Result<Option<Vec<(String, String)>>> {
    let Some(raw) = input.get("answers") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let map = raw.as_object().context("answers must be an object")?;
    let mut out = Vec::with_capacity(map.len());
    for (question, value) in map {
        let answer = value
            .as_str()
            .with_context(|| format!("answers.{question} must be a string"))?;
        out.push((question.clone(), answer.to_owned()));
    }
    Ok(Some(out))
}

/// `mapToolResultToToolResultBlockParam` from the legacy tool.
pub fn format_answers(
    answers: &[(String, String)],
    annotations: &[(String, Annotation)],
) -> String {
    let text = answers
        .iter()
        .map(|(question, answer)| {
            let mut parts = vec![format!("\"{question}\"=\"{answer}\"")];
            if let Some(annotation) = annotations
                .iter()
                .find(|(name, _)| name == question)
                .map(|(_, annotation)| annotation)
            {
                if let Some(preview) = &annotation.preview {
                    parts.push(format!("selected preview:\n{preview}"));
                }
                if let Some(notes) = &annotation.notes {
                    parts.push(format!("user notes: {notes}"));
                }
            }
            parts.join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "User has answered your questions: {text}. You can now continue with the user's answers in mind."
    )
}

/// Validate and answer an `AskUserQuestion` call.
pub fn execute(
    responder: Option<&Arc<dyn QuestionResponder>>,
    preview_format: PreviewFormat,
    input: &Value,
) -> Result<String> {
    super::workspace::Workspace::validate_input_allow_extra(input, &["questions"])?;
    if let Some(map) = input.as_object() {
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "questions" | "answers" | "annotations" | "metadata"
            ) {
                bail!("tool input must contain only questions, answers, annotations, metadata");
            }
        }
    }
    let questions = parse_questions(input)?;
    if preview_format == PreviewFormat::Html {
        for question in &questions {
            for option in &question.options {
                if let Some(error) = validate_html_preview(option.preview.as_deref()) {
                    bail!(
                        "Option \"{}\" in question \"{}\": {error}",
                        option.label,
                        question.question
                    );
                }
            }
        }
    }
    let input_answers = parse_answers(input)?;
    let input_annotations = parse_annotations(input)?;
    let (answers, annotations) = match input_answers {
        Some(answers) => (answers, input_annotations),
        None => match responder {
            Some(responder) => {
                let collected = responder.answer(&questions)?;
                let annotations = if collected.annotations.is_empty() {
                    input_annotations
                } else {
                    collected.annotations
                };
                (collected.answers, annotations)
            }
            None => bail!(
                "AskUserQuestion requires an interactive answer source; none is configured for this session."
            ),
        },
    };
    Ok(format_answers(&answers, &annotations))
}

/// Structured output for callers that need the question/answer objects.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn outcome_json(
    questions: &[Question],
    answers: &[(String, String)],
    annotations: &[(String, Annotation)],
) -> Value {
    let question_json = questions
        .iter()
        .map(|question| {
            json!({
                "question": question.question,
                "header": question.header,
                "multiSelect": question.multi_select,
                "options": question.options.iter().map(|option| {
                    let mut value = json!({
                        "label": option.label,
                        "description": option.description,
                    });
                    if let Some(preview) = &option.preview {
                        value["preview"] = json!(preview);
                    }
                    value
                }).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    let answers_json = answers
        .iter()
        .map(|(question, answer)| (question.clone(), json!(answer)))
        .collect::<serde_json::Map<String, Value>>();
    let mut output = json!({
        "questions": question_json,
        "answers": answers_json,
    });
    if !annotations.is_empty() {
        let mut map = serde_json::Map::new();
        for (question, annotation) in annotations {
            let mut value = serde_json::Map::new();
            if let Some(preview) = &annotation.preview {
                value.insert("preview".into(), json!(preview));
            }
            if let Some(notes) = &annotation.notes {
                value.insert("notes".into(), json!(notes));
            }
            map.insert(question.clone(), Value::Object(value));
        }
        output["annotations"] = Value::Object(map);
    }
    output
}

pub(crate) fn definition() -> super::ToolDefinition {
    definition_for(session_preview_format())
}

/// [`definition`] with the preview format injected, so the advertised arm is
/// testable without mutating the process environment.
///
/// Both descriptions honor the session's preview capabilities. In particular,
/// SDK clients without a preview format receive no preview instructions.
pub(crate) fn definition_for(format: PreviewFormat) -> super::ToolDefinition {
    let mut brief = String::from(concat!(
        "Clarify requirements or choices with the user. Put a recommended option first and ",
        "label it (Recommended). Other is supplied automatically. Ask about requirements ",
        "before finalizing a plan. Use ExitPlanMode to present the plan for approval."
    ));
    match format {
        PreviewFormat::None => {}
        PreviewFormat::Markdown => brief.push_str(
            " For visual comparisons on single-select questions, options may include Markdown previews.",
        ),
        PreviewFormat::Html => brief.push_str(concat!(
            " For visual comparisons on single-select questions, use self-contained HTML preview ",
            "fragments with inline styles. Omit html, body, script and style tags."
        )),
    }
    super::ToolDefinition::new(
        ASK_USER_QUESTION_TOOL_NAME,
        ask_user_description_for(format),
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "description": "Questions to ask the user (1-4 questions)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {
                                "type": "string",
                                "description": "The complete question to ask the user. Should be clear, specific, and end with a question mark. Example: \"Which library should we use for date formatting?\" If multiSelect is true, phrase it accordingly, e.g. \"Which features do you want to enable?\""
                            },
                            "header": {
                                "type": "string",
                                "description": format!("Very short label displayed as a chip/tag (max {} chars). Examples: \"Auth method\", \"Library\", \"Approach\".", ASK_USER_QUESTION_TOOL_CHIP_WIDTH)
                            },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "description": "The available choices for this question. Must have 2-4 options. Each option should be a distinct, mutually exclusive choice (unless multiSelect is enabled). There should be no 'Other' option, that will be provided automatically.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {
                                            "type": "string",
                                            "description": "The display text for this option that the user will see and select. Should be concise (1-5 words) and clearly describe the choice."
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "Explanation of what this option means or what will happen if chosen. Useful for providing context about trade-offs or implications."
                                        },
                                        "preview": {
                                            "type": "string",
                                            "description": "Optional preview content rendered when this option is focused. Use for mockups, code snippets, or visual comparisons that help users compare options. See the tool description for the expected content format."
                                        }
                                    },
                                    "required": ["label", "description"],
                                    "additionalProperties": false
                                }
                            },
                            // `multiSelect` is in this list, not just in
                            // `properties`. Legacy's item schema is
                            // `z.object({...})` with `multiSelect` carrying a
                            // `.default(false)` — and `zodToJsonSchema` renders a
                            // defaulted key as REQUIRED. Captured in
                            // `.tmp-r50l1-schema.json`: items `required` is
                            // `["question","header","options","multiSelect"]`, and
                            // the Rust list had three of those four.
                            "multiSelect": {
                                "type": "boolean",
                                "default": false,
                                "description": "Set to true to allow the user to select multiple options instead of just one. Use when choices are not mutually exclusive."
                            }
                        },
                        "required": ["question", "header", "options", "multiSelect"],
                        "additionalProperties": false
                    }
                },
                "answers": {
                    "type": "object",
                    "description": "User answers collected by the permission component",
                    // `.record(z.string(), z.string())` emits `propertyNames` on
                    // the wire; without it the object is a different contract.
                    "propertyNames": {"type": "string"},
                    "additionalProperties": {"type": "string"}
                },
                "annotations": {
                    "type": "object",
                    "description": "Optional per-question annotations from the user (e.g., notes on preview selections). Keyed by question text.",
                    "propertyNames": {"type": "string"},
                    "additionalProperties": {
                        "type": "object",
                        "properties": {
                            "preview": {
                                "type": "string",
                                "description": "The preview content of the selected option, if the question used previews."
                            },
                            "notes": {
                                "type": "string",
                                "description": "Free-text notes the user added to their selection."
                            }
                        },
                        "additionalProperties": false
                    }
                },
                "metadata": {
                    "type": "object",
                    "description": "Optional metadata for tracking and analytics purposes. Not displayed to user.",
                    "properties": {
                        "source": {
                            "type": "string",
                            "description": "Optional identifier for the source of this question (e.g., \"remember\" for /remember command). Used for analytics tracking."
                        }
                    },
                    "additionalProperties": false
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        }),
    )
    .with_function_description(brief)
}
