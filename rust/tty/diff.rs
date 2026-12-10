//! Structured diff rendering for the terminal transcript.
//!
//! This is the Rust counterpart of the legacy chain
//! `getPatchForDisplay`/`getPatchFromContents` (`src/utils/diff.ts:128`, `:81`) →
//! `StructuredDiffList` (`src/components/StructuredDiffList.tsx:16`) →
//! `StructuredDiff` (`src/components/StructuredDiff.tsx:95`) → `ColorDiff::render`
//! (`src/native-ts/color-diff/index.ts:860`).
//!
//! Two things matter for parity and both were verified in the legacy source:
//!
//! 1. **The differ is a JS Myers port, not `git diff`.** `src/utils/diff.ts:1`
//!    imports `structuredPatch` from the npm `diff` package (installed version
//!    8.0.4, `node_modules/diff/package.json`), and `src/utils/diff.ts:94-106`
//!    calls it with `context: CONTEXT_LINES`. No git process is involved on the
//!    tool-result path. The crate already carries a port of that exact algorithm
//!    (`crate::attachments::structured_patch`, `rust/attachments.rs:5262`, whose
//!    hunk-assembly mirrors `node_modules/diff/dist/diff.js:1515-1611`), so this
//!    module reuses it rather than inventing a second differ.
//! 2. **The renderer prints no `@@` header at all.** `ColorDiff::render` walks
//!    `hunk.lines` and emits one gutter-prefixed row per line
//!    (`src/native-ts/color-diff/index.ts:877-895`, `:913-930`). Hunk headers are
//!    replaced by a bare `...` separator between hunks
//!    (`src/components/StructuredDiffList.tsx:26-28`). Anything that looks like a
//!    `+++`/`---`/`@@` line would be an invention.
//!
//! Two rendering surfaces share one layout pass:
//!
//! * [`render_hunk`]/[`render_hunks`]/[`edit_diff_rows`] stay pure `String` builders for
//!   byte-pinned tests and callers that wrap rows in their own style.
//! * [`render_hunk_styled`]/[`render_hunks_styled`]/[`render_diff_styled`] emit ratatui
//!   [`Line`]s whose spans carry the theme's `diffAdded`/`diffRemoved`/`subtle` colours.
//!   Styling never enters the text, so the colour ladder alone gates SGR and copy/selection
//!   is unaffected.
//!
//! No file reads and no terminal writes happen here; width and the palette arrive as
//! parameters so the rendering stays pinnable by offline tests.
//!
//! Wired into the Edit approval dialog, transcript tool rows and the `/diff`
//! dialog (`diff_dialog.rs`). `/diff` consumes the styled form; the first two
//! still consume the plain form and can switch to [`edit_diff_styled`] /
//! [`render_hunks_styled`] without changing layout. [`cap_rows`] remains
//! available for capped views; [`MAX_LINES_PER_FILE`] and
//! [`DIFF_TRUNCATED_NOTICE`] are used by `/diff`.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use crate::attachments::{PatchHunk, structured_patch};
use crate::tty::theme::Theme;

/// `CONTEXT_LINES` — `src/utils/diff.ts:9`.
pub(crate) const CONTEXT_LINES: usize = 3;

/// `MAX_LINES_PER_FILE` — `src/utils/gitDiff.ts:38`. Only the `/diff` dialog
/// path (which *does* shell out to git) uses this; the tool-result path that
/// this module mirrors has no row cap at all.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) const MAX_LINES_PER_FILE: usize = 400;

/// The notice the dialog appends when it hit that cap —
/// `src/components/diff/DiffDetailView.tsx:263`. Kept as one constant so a
/// future wiring site cannot reword it.
pub(crate) const DIFF_TRUNCATED_NOTICE: &str = "\u{2026} diff truncated (exceeded 400 line limit)";

/// Between-hunk separator text — `src/components/StructuredDiffList.tsx:27`
/// renders `<Text dimColor>...</Text>`, three literal dots, no gutter.
pub(crate) const HUNK_SEPARATOR: &str = "...";

/// jsdiff's marker for a line that had no trailing `\n` —
/// `node_modules/diff/dist/diff.js:1595`, spliced in by the tidy pass that
/// `rust/attachments.rs:5341-5353` already reproduces. Note it is *not* a diff
/// line: `ColorDiff` classifies it as context (`parseMarker`,
/// `src/native-ts/color-diff/index.ts:838-840`), which is observable in the
/// line numbering — see `no_trailing_newline_matches_legacy_numbering_shift`.
#[allow(dead_code)]
const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";

/// Colour anchors for the three row kinds. Deliberately just opaque prefix
/// strings: the legacy renderer emits per-token *background* spans built by
/// `buildTheme`/`lineBackground`/`wordBackground`
/// (`src/native-ts/color-diff/index.ts:768-817`), and byte parity with that
/// pipeline is not claimed here. `PLAIN` is the honest default — the shape and
/// numbering are then fully testable, and a palette can be passed in by the
/// caller that owns theme mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiffStyle {
    /// Emitted before an added row's gutter.
    pub added: &'static str,
    /// Emitted before a removed row's gutter.
    pub removed: &'static str,
    /// Emitted before a context row's gutter.
    pub context: &'static str,
    /// Emitted around the `...` separator row.
    pub separator: &'static str,
    /// Emitted at the end of every styled row.
    pub reset: &'static str,
}

impl DiffStyle {
    /// No colour at all.
    pub(crate) const PLAIN: DiffStyle = DiffStyle {
        added: "",
        removed: "",
        context: "",
        separator: "",
        reset: "",
    };
}

/// Render options. `width` is the *total* column budget for the block, matching
/// legacy's `width` prop (`StructuredDiff.tsx:110` clamps it with
/// `Math.max(1, Math.floor(width))`); the gutter is carved out of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DiffRenderOptions {
    /// Total available columns, gutter included.
    pub width: usize,
    /// Colour anchors.
    pub style: DiffStyle,
    /// Pad changed rows with spaces out to the content width so a background
    /// colour reaches the right edge — `wrapText`'s padding loop,
    /// `src/native-ts/color-diff/index.ts:713-723`. Invisible without colours.
    pub pad_changed_lines: bool,
}

impl Default for DiffRenderOptions {
    fn default() -> Self {
        DiffRenderOptions {
            width: 80,
            style: DiffStyle::PLAIN,
            pad_changed_lines: false,
        }
    }
}

/// `maxLineNumber` — `src/native-ts/color-diff/index.ts:832-836`, with the
/// `Math.max(..., 1)` floor the React wrapper applies
/// (`src/components/StructuredDiff.tsx:47`). The floor matters for an empty
/// hunk, where both ends would otherwise be `0`.
pub(crate) fn max_line_number(hunk: &PatchHunk) -> u64 {
    let old_end = hunk
        .old_start
        .checked_add(hunk.old_lines)
        .and_then(|v| v.checked_sub(1))
        .unwrap_or(0);
    let new_end = hunk
        .new_start
        .checked_add(hunk.new_lines)
        .and_then(|v| v.checked_sub(1))
        .unwrap_or(0);
    old_end.max(new_end).max(1)
}

/// `computeGutterWidth` — `src/components/StructuredDiff.tsx:46-49`:
/// `marker (1) + space + right-aligned line number + space`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn gutter_width(hunk: &PatchHunk) -> usize {
    max_line_number(hunk).to_string().len() + 3
}

/// `effectiveWidth` — `src/native-ts/color-diff/index.ts:873`,
/// `Math.max(1, width - maxDigits - 2 - 1)`. The `-2` is the two gutter spaces,
/// the `-1` is the marker column. Never zero, so a one-column terminal still
/// emits rows rather than looping.
pub(crate) fn content_width(width: usize, max_digits: usize) -> usize {
    width.saturating_sub(max_digits + 3).max(1)
}

/// `convertLeadingTabsToSpaces` — `src/utils/file.ts:137-142`. Each *leading*
/// tab becomes two spaces; the fast path when the content has no tab is part of
/// the legacy behaviour and is reproduced because callers feed this whole-file
/// strings.
pub(crate) fn convert_leading_tabs_to_spaces(content: &str) -> String {
    if !content.contains('\t') {
        return content.to_owned();
    }
    let mut out = String::with_capacity(content.len());
    for (i, line) in content.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let tabs = line.len() - line.trim_start_matches('\t').len();
        out.push_str(&"  ".repeat(tabs));
        out.push_str(&line[tabs..]);
    }
    out
}

/// Display width of one grapheme cluster — the `stringWidth` the legacy gutter
/// and wrap maths use (`src/native-ts/color-diff/index.ts:659-661`).
///
/// This is the crate's measured Bun rule ([`crate::skills::string_width`]):
/// East Asian Wide/Fullwidth and emoji clusters are two columns, combining marks
/// and control characters zero, East Asian Ambiguous narrow
/// (`ambiguousIsNarrow: true`). A hand-rolled range table used to live here, and
/// it disagreed with that rule in two visible directions:
///
/// * an emoji outside U+1F300–U+1F64F / U+1F900–U+1F9FF measured **one** column
///   (`🚀` U+1F680, `🛸` U+1F6F8, flags U+1F1E6–U+1F1FF), so a changed row
///   painted a cell wider than the budget it was wrapped and padded for: its
///   right-hand background stopped short of the column other rows reach and the
///   painter clipped the last glyph;
/// * a ZWJ or VS16 cluster measured the sum of its parts (`👩‍💻` = 4), which
///   under-padded the row and moved every wrap point after it.
pub(crate) fn cluster_width(text: &str) -> usize {
    crate::skills::string_width(text)
}

/// `stringWidth` for a whole string: the sum of its clusters' widths, because
/// the legacy answer is a sum (`"a\nb"` is 2, not the 1 a max-line measure
/// returns) and a diff chunk never spans a line break.
pub(crate) fn display_width(text: &str) -> usize {
    cluster_width(text)
}

/// `diffLinesResultToPatch` + `CONTEXT_LINES`, run over the display-normalised
/// (tab-expanded) inputs, exactly as `getPatchFromContents` does
/// (`src/utils/diff.ts:81-114`). An empty `Vec` means legacy renders nothing:
/// identical inputs produce no hunks (`node_modules/diff/dist/diff.js:1530`
/// only opens a range when a component is added or removed), and the legacy
/// timeout path likewise degrades to `[]` (`src/utils/diff.ts:107-109`).
pub(crate) fn diff_hunks(old_content: &str, new_content: &str) -> Vec<PatchHunk> {
    let old = convert_leading_tabs_to_spaces(old_content);
    let new = convert_leading_tabs_to_spaces(new_content);
    structured_patch(&old, &new, CONTEXT_LINES).unwrap_or_default()
}

/// Which semantic family a rendered row belongs to. The styled renderer maps these to
/// theme tokens; the string renderer maps them to [`DiffStyle`] prefixes for callers that
/// still need a `String`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Added,
    Removed,
    Context,
}

/// One hunk's textual rows plus their family, shared by [`render_hunk`] (prefix strings) and
/// [`render_hunk_styled`] (ratatui spans). Keeping the layout in one place is what stops the
/// coloured path from drifting away from the byte-pinned one.
fn render_hunk_rows(hunk: &PatchHunk, options: &DiffRenderOptions) -> Vec<(RowKind, String)> {
    let max_digits = max_line_number(hunk).to_string().len();
    let budget = content_width(options.width, max_digits);
    let mut old_line = hunk.old_start;
    let mut new_line = hunk.new_start;

    let mut rows = Vec::with_capacity(hunk.lines.len());
    for raw in &hunk.lines {
        // `parseMarker(rawLine.slice(0, 1))` + `rawLine.slice(1)`
        // (index.ts:878-879). The slice is UNCONDITIONAL, so the
        // `\ No newline at end of file` row loses its backslash, is classified
        // as context, and renders as "  No newline…". Reproduced, not fixed —
        // see the no-newline test.
        let first = raw.chars().next();
        let marker = match first {
            Some('+') => '+',
            Some('-') => '-',
            _ => ' ',
        };
        let kind = match marker {
            '+' => RowKind::Added,
            '-' => RowKind::Removed,
            _ => RowKind::Context,
        };
        let code = &raw[first.map_or(0, char::len_utf8)..];

        let line_number = match marker {
            '+' => {
                let n = new_line;
                new_line += 1;
                n
            }
            '-' => {
                let n = old_line;
                old_line += 1;
                n
            }
            _ => {
                let n = new_line;
                old_line += 1;
                new_line += 1;
                n
            }
        };

        let changed = marker != ' ';
        let number_field = max_digits + 2;

        let chunks = wrap_to_width(code, budget);
        for (index, chunk) in chunks.into_iter().enumerate() {
            let mut row = String::new();
            // `addMarker` runs first (index.ts:927) and `addLineNumber` second
            // (:928), each `unshift`ing, so the NUMBER FIELD ends up leftmost:
            // `prefix + marker + code`.
            if index == 0 {
                // `` ` ${String(h.lineNumber).padStart(maxDigits)} ` `` —
                // index.ts:740, i.e. exactly `max_digits + 2` columns.
                row.push(' ');
                for _ in 0..max_digits.saturating_sub(digits(line_number)) {
                    row.push(' ');
                }
                row.push_str(&line_number.to_string());
                row.push(' ');
            } else {
                // continuation rows blank the whole field — index.ts:741
                for _ in 0..number_field {
                    row.push(' ');
                }
            }
            row.push(marker);
            row.push_str(&chunk);
            if options.pad_changed_lines && changed {
                let used = display_width(&chunk);
                if used < budget {
                    for _ in 0..budget - used {
                        row.push(' ');
                    }
                }
            }
            rows.push((kind, row));
        }
    }
    rows
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn row_prefix(kind: RowKind, style: &DiffStyle) -> &'static str {
    match kind {
        RowKind::Added => style.added,
        RowKind::Removed => style.removed,
        RowKind::Context => style.context,
    }
}

/// One hunk's rendered rows. See the module docs for why there is no `@@` line.
pub(crate) fn render_hunk(hunk: &PatchHunk, options: &DiffRenderOptions) -> Vec<String> {
    render_hunk_rows(hunk, options)
        .into_iter()
        .map(|(kind, row)| {
            format!(
                "{}{row}{}",
                row_prefix(kind, &options.style),
                options.style.reset
            )
        })
        .collect()
}

/// `renderColorDiff` + `StructuredDiffList`: every hunk's rows, joined by the
/// `...` separator row. Legacy passes *one hunk per `StructuredDiff`* and puts a
/// `<Text dimColor>...</Text>` row between them, so the separator carries no
/// gutter padding.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn render_diff(
    old_content: &str,
    new_content: &str,
    options: &DiffRenderOptions,
) -> Vec<String> {
    render_hunks(&diff_hunks(old_content, new_content), options)
}

/// The same, for hunks the caller already computed (`getPatchForDisplay` takes
/// file contents + edits, so a wiring site that has those should use this).
pub(crate) fn render_hunks(hunks: &[PatchHunk], options: &DiffRenderOptions) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if index > 0 {
            rows.push(format!(
                "{}{HUNK_SEPARATOR}{}",
                options.style.separator, options.style.reset
            ));
        }
        rows.extend(render_hunk(hunk, options));
    }
    rows
}

/// The theme style for one row family. Changed rows paint a background from the semantic
/// `diffAdded`/`diffRemoved` tokens with the theme's primary text on top; context rows use
/// `subtle`; the between-hunk `...` is subdued. All of it is a ratatui [`Style`], so the
/// colour ladder alone decides whether SGR reaches the terminal (level 0 drops it), and no
/// escape sequence ever enters the row string or the copy buffer.
fn row_kind_style(kind: RowKind, theme: &Theme) -> Style {
    let mut style = match kind {
        RowKind::Added | RowKind::Removed => theme.style("text").unwrap_or_default(),
        RowKind::Context => theme.style("subtle").unwrap_or_default(),
    };
    let token = match kind {
        RowKind::Added => "diffAdded",
        RowKind::Removed => "diffRemoved",
        RowKind::Context => return style,
    };
    if let Some(background) = theme.color(token) {
        // The tint carries the semantics; the foreground has to stay legible
        // on it. Extended palettes pair mid-tone text with mid-tone tints, so
        // keep `text` only when it clears the contrast floor.
        style = style
            .fg(theme.readable_foreground_on(background))
            .bg(background);
    }
    style
}

fn separator_style(theme: &Theme) -> Style {
    theme
        .style("subtle")
        .unwrap_or_default()
        .add_modifier(Modifier::DIM)
}

/// One hunk as styled rows. `pad_changed_lines` is always on here so a changed row's
/// background reaches the content width; context rows stay exactly as wide as their text.
pub(crate) fn render_hunk_styled(
    hunk: &PatchHunk,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let options = DiffRenderOptions {
        width,
        style: DiffStyle::PLAIN,
        pad_changed_lines: true,
    };
    render_hunk_rows(hunk, &options)
        .into_iter()
        .map(|(kind, row)| Line::from(Span::styled(row, row_kind_style(kind, theme))))
        .collect()
}

/// Every hunk as styled rows, with the same `...` separator row the string renderer uses.
pub(crate) fn render_hunks_styled(
    hunks: &[PatchHunk],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut rows: Vec<Line<'static>> = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if index > 0 {
            rows.push(Line::from(Span::styled(
                HUNK_SEPARATOR.to_owned(),
                separator_style(theme),
            )));
        }
        rows.extend(render_hunk_styled(hunk, width, theme));
    }
    rows
}

/// [`render_diff`] for a caller that owns a palette: the same bytes and layout, now painted
/// with [`render_hunks_styled`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn render_diff_styled(
    old_content: &str,
    new_content: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_hunks_styled(&diff_hunks(old_content, new_content), width, theme)
}

/// One file-edit diff body, from the *tool input alone*.
///
/// The legacy counterpart is `FileEditToolDiff`'s inputs-only fallback —
/// `diffToolInputsOnly` (`src/components/FileEditToolDiff.tsx:161-171`), which is
/// what the **Edit permission dialog** renders whenever it cannot scan the target
/// file (`:118` `openForScan` → null, `:139-141` truncated/empty window,
/// `:156-159` any throw). For each surviving edit it calls
/// `getPatchForDisplay({filePath, fileContents: edit.old_string, edits: [edit]})`
/// and flattens the hunks, and `DiffBody` renders them through
/// `StructuredDiffList` at `width={columns}` (`:69`). Because
/// `getPatchForDisplay` replaces the first (and here only) occurrence of
/// `old_string` inside a string that *is* `old_string`, its before/after pair is
/// exactly `old_string`/`new_string` — so `diff_hunks` reproduces it, and
/// `replace_all` (`:148-160`) changes nothing for the same reason.
///
/// [`None`] means "legacy has no structured-diff body derived from this input",
/// so the caller skips the block rather than inventing a shape:
///
/// * `Write` — the dialog reads the file itself (`FileWritePermissionRequest.tsx:57-71`)
///   and only then diffs. When the path does not exist `hunks` is `null` and
///   `FileWriteToolDiff.tsx:65` renders `HighlightedCode`, not a diff; when it
///   exists the old side is `readFileSync` content, which is not in the input.
///   The transcript result path is the same story: `'create'` →
///   `FileWriteToolCreatedMessage`/`HighlightedCode` (`src/tools/FileWriteTool/UI.tsx:396`),
///   `'update'` → a `structuredPatch` the tool computed from the original file
///   (`:401`). So an empty-old `Write` has no legacy diff to match — the
///   all-added rows for an empty old side come from `Edit` with
///   `old_string: ""` (`loadDiffData` → `diffToolInputsOnly`, as above).
/// * `NotebookEdit` — `NotebookEditToolDiff.tsx:209` shows `HighlightedCode` for
///   `insert`/`delete` and, for `replace`, a diff against the *existing cell
///   source* it parsed out of the notebook (`:124 oldSource`), never against
///   something in the input.
/// * any other tool, and an `Edit` whose `old_string`/`new_string` are absent or
///   not strings — legacy's filter at `:107` drops those, and a call with only
///   unusable fields has nothing to render.
fn edit_diff_hunks(name: &str, input: &serde_json::Value) -> Option<Vec<PatchHunk>> {
    if name != "Edit" {
        return None;
    }
    // `loadDiffData` reads either the single-edit shape the Edit tool sends
    // (`FileEditPermissionRequest.tsx:137-143`) or the `edits` array of the
    // hashline/multi-edit path (`FileEditTool/UI.tsx:117`), filtering each entry
    // by both fields being present (`FileEditToolDiff.tsx:107`).
    let mut edits: Vec<(&str, &str)> = Vec::new();
    match input.get("edits").and_then(|value| value.as_array()) {
        Some(list) => {
            for edit in list {
                if let (Some(old), Some(new)) = (
                    string_field(edit, "old_string"),
                    string_field(edit, "new_string"),
                ) {
                    edits.push((old, new));
                }
            }
        }
        None => {
            let old = string_field(input, "old_string")?;
            let new = string_field(input, "new_string")?;
            edits.push((old, new));
        }
    }
    let mut hunks: Vec<PatchHunk> = Vec::new();
    for (old, new) in edits {
        // `flatMap`, not one diff of the concatenation: each edit contributes its
        // own hunks, and `StructuredDiffList` puts a `...` row between every pair
        // (`src/components/StructuredDiffList.tsx:25-28`).
        hunks.extend(diff_hunks(old, new));
    }
    Some(hunks)
}

/// [`edit_diff_hunks`] rendered as plain strings. Used by callers that apply their own
/// style to the whole row; it embeds no SGR whatever the terminal supports.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn edit_diff_rows(
    name: &str,
    input: &serde_json::Value,
    width: usize,
) -> Option<Vec<String>> {
    let hunks = edit_diff_hunks(name, input)?;
    let options = DiffRenderOptions {
        width,
        ..DiffRenderOptions::default()
    };
    Some(render_hunks(&hunks, &options))
}

/// The same rows as [`edit_diff_rows`], styled at the ratatui layer from `theme`. This is
/// the form the Edit permission dialog and transcript body should use; it never puts an
/// escape sequence into the row text, so level-0 output and copy/selection stay clean.
pub(crate) fn edit_diff_styled(
    name: &str,
    input: &serde_json::Value,
    width: usize,
    theme: &Theme,
) -> Option<Vec<Line<'static>>> {
    edit_diff_hunks(name, input).map(|hunks| render_hunks_styled(&hunks, width, theme))
}

/// A string field that is *present and a string*. An empty string counts:
/// `old_string: ""` is legacy's create shape, not a missing field.
fn string_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|value| value.as_str())
}

/// The dialog's cap, as a pure function: keep the first `max_rows` rows and
/// report whether anything was dropped so the caller can append
/// [`DIFF_TRUNCATED_NOTICE`]. `src/utils/gitDiff.ts:38` bounds *input* lines
/// before rendering; capping rendered rows is what a terminal writer actually
/// needs, and the two coincide for a one-row-per-line renderer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn cap_rows(rows: Vec<String>, max_rows: usize) -> (Vec<String>, bool) {
    if rows.len() <= max_rows {
        return (rows, false);
    }
    let mut kept = rows;
    kept.truncate(max_rows);
    (kept, true)
}

/// `wrapText` (`src/native-ts/color-diff/index.ts:663-724`) for a single style
/// block: fill by codepoint, break before the first character that would
/// overflow, and force one codepoint when a line starts too narrow — so a
/// one-column budget still makes progress instead of looping forever.
fn wrap_to_width(text: &str, budget: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    // Per cluster, not per scalar: a code point split out of a ZWJ sequence or
    // away from its base would be measured as a glyph of its own and painted as
    // two cells the row never budgeted for.
    for glyph in ratatui::text::Span::raw(text).styled_graphemes(ratatui::style::Style::default()) {
        let w = cluster_width(glyph.symbol);
        if used + w > budget && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push_str(glyph.symbol);
        used += w;
    }
    out.push(current);
    out
}

fn digits(number: u64) -> usize {
    number.to_string().len()
}
























































































































































































































































































































































































































































































































































































 
