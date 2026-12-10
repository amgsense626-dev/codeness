//! Assistant-message markdown styling for the transcript rows.
//!
//! Wave-6's open list recorded "no markdown styling"; this closes it. The
//! legacy render path is `AssistantTextMessage.tsx:241` (`<Markdown>{text}</Markdown>`)
//! and `AssistantThinkingMessage.tsx:69` (`<Markdown dimColor>`), which lexes
//! through `marked` and emits ANSI strings via `formatToken`
//! (`src/utils/markdown.ts:49-280`). This module is the port of `formatToken`
//! onto ratatui `Style`: every rule pinned in the tests is cited to
//! `.tmp-vim-probe/markdown-ansi-oracle.ts` (and `markdown-ansi-oracle2/3/4.ts`),
//! which run the REAL legacy `applyMarkdown` under bun with `chalk.level = 1`
//! against the `dark-ansi` theme and print the exact bytes it emits.
//!
//! - Tables — `Markdown.tsx:144-146` routes a top-level `table` token away
//!   from `formatToken` into `MarkdownTable.tsx`, a box-drawing grid with
//!   column sizing, cell wrapping, a vertical key-value fallback and a
//!   post-layout resize check. [`styled_rows`] recognises the same token and
//!   emits those lines as plain rows (see [`table_lines`]). The geometry below
//!   was DERIVED from `.tmp-vim-probe/markdown-table-oracle2.json` and
//!   `oracle4/5`, which drive the REAL `<MarkdownTable>` through the repo's
//!   own in-process Ink pipeline (reconciler + yoga + `Output` → `Screen`) and
//!   dump the screen cells back to ANSI.
//!
//!   **HONEST STATUS — the geometry is PINNED AGAINST THE ORACLE for all 26
//!   cases.** `table_geometry_matches_the_legacy_oracle` reads
//!   `tests/golden/markdown_table_oracle2.json` (the driver's verbatim stdout,
//!   copied into the tracked tree because `.tmp-vim-probe/` is untracked) and
//!   compares every case's composed geometry, and
//!   `markdown_token_split_matches_the_legacy_oracle` compares the baseline's
//!   `md:*` family, which is the only place the TOP-LEVEL split
//!   (`Markdown.tsx:143-151`) is exercised — see "Which renderer a table token
//!   gets" below for why that split needs exercising at all. Both keep a
//!   `KNOWN_*_DIVERGENCES` list that the test
//!   asserts equals the set of cases that actually diverge — in either direction —
//!   so a new divergence fails and a repair fails until its name is removed.
//!   `KNOWN_TABLE_ORACLE_DIVERGENCES` is empty, and so is
//!   `KNOWN_MD_ORACLE_DIVERGENCES` — `quote_then_table`, the last case in either
//!   list, is repaired (see the nested-table rule below).
//!   Reaching 26/26 on the table cases also fixed two genuine bugs the comparison
//!   exposed: [`wrap_styled`] truncated over-long tokens instead of breaking them,
//!   and [`parse_link_destination`] was more permissive than `marked`, swallowing
//!   a link title into the URL on ordinary valid markdown.
//!   See `docs/rust-rewrite/DEFECT-markdown-table-geometry.md`.
//!   NOT compared: ANSI bytes. Geometry is what this module's logic decides; the
//!   styles come from the lexer paths `format_token`'s own tests cover.
//!   Two limits, each measured:
//!   * **Terminal width.** The message renderer passes its body width to
//!     [`styled_rows_at_width`]. Only [`styled_rows`], for callers without a
//!     viewport, assumes [`TABLE_ASSUMED_TERMINAL_WIDTH`].
//!   * **Cell wrapping is npm `wrap-ansi`, not `Bun.wrapAnsi`.** The pinned bun
//!     (`.loop/tools/bun-v1.3.5`) reports no `Bun.wrapAnsi`, so `wrapAnsi.ts:18`
//!     always selects the npm implementation — the one [`TableCell::wrap`]
//!     ports. It uses ratatui's extended grapheme clusters for the cell widths
//!     and break positions, including clusters that cross inline style runs.
//!
//! ### Which renderer a table token gets
//!
//! There are two, and which one applies is decided by the token's DEPTH, not by
//! the source. `Markdown.tsx:143-151` routes only TOP-LEVEL `table` tokens to
//! `<MarkdownTable>` — the box-drawing grid in [`table_lines`]. A `table` token
//! that `marked` nested inside another block never reaches that split, so it
//! falls through to `formatToken`'s own `table` branch (`markdown.ts:203-257`),
//! which is a different renderer: padded pipe rows, no borders, no wrapping, no
//! vertical fallback, and it inherits its enclosing block's styling. That branch
//! is [`format_token_table_lines`].
//!
//! `> q \`x\`\n| a |\n|---|\n| 1 |` is the case that separates them. marked does
//! NOT refuse to lex that table — it lexes one and nests it inside the
//! blockquote token (probe: `blockquote > [paragraph, table]`) — so legacy emits
//! the pipe rows *behind* the dim `▎`, italic (oracle2 `md:quote_then_table`).
//! An earlier note here claimed "the table lexer never runs" for this shape;
//! that is wrong, and reading the divergence as intentional cost a round. The
//! rule: a `>` line with content, followed immediately (no blank line) by a
//! table header, keeps the table nested; a blank line, or a bare `>` marker, ends
//! the quote and the table becomes top-level, so it gets the grid. A heading,
//! `hr` or fence between them also yields a top-level table — legacy cuts the
//! quote there, and this port's quote branch stops at those shapes because it
//! consumes one `>` line per row. Each side of that boundary is pinned by the
//! tests `a_table_right_after_a_quote_line_is_nested_and_gets_no_grid` and
//! `a_blank_or_bare_marker_line_makes_the_table_top_level_again`.
//!
//! **DIVERGENCE, recorded not fixed — a table whose own lines carry the quote
//! marker is not padded.** `> q\n> | a |\n> |---|\n> | 1 |` is nested in legacy
//! too (marked strips each line's `>` before lexing), so legacy pads it to cell
//! width — `▎ | a   |`, `▎ |-----|`, `▎ | 1   |` — while this port emits those
//! source lines verbatim behind the bar (`▎ | a |`). Every one of those lines
//! starts with `>`, so the quote branch claims it before the table branch can,
//! and the row is the inline styling of the marker's own body. No oracle case
//! covers the shape; the test
//! `quote_marker_prefixed_table_rows_are_not_padded` pins what the port does
//! today, so a change here is at least visible.
//!
//! **ONE NESTED SHAPE IS STILL OPEN — a table inside a list item.** marked nests
//! that too (`list > [text, table]`), and legacy renders it through the same
//! [`format_token_table_lines`] branch, unbarred — `- item` followed by
//! `| a |`/`|---|`/`| 1 |` renders as `| a   |`, `|-----|`, `| 1   |`, with no bar
//! and no grid. This port still draws the grid there, so `- item` followed by a
//! table is a divergence not covered by any oracle case (`MD_ORACLE_CASES` has no
//! list-then-table entry). It is recorded here rather than fixed, because the
//! brief scopes this lane to the quoted case and the list scanner owns a separate
//! run/looseness model; the test `a_table_in_a_list_item_still_draws_a_grid` pins
//! what the port does today, so the gap cannot be silently widened.
//!
//! The oracle paths below describe the preview/compatibility renderer. Chat rows
//! use [`message_rows`]: fenced code additionally receives per-language coloring,
//! loose items keep their markers and rules do not join the next paragraph.
//!
//! What the compatibility renderer deliberately does NOT port, and why:
//! - Syntax highlighting of fenced code — with `highlight = null` (the
//!   fallback `<Markdown>` uses until cli-highlight resolves, `Markdown.tsx:94`,
//!   and the only shape this port can reach) legacy emits the code text
//!   verbatim: `markdown.ts:73-74` returns `token.text + EOL`. The oracle's
//!   `code_fenced` case confirms: no escape bytes at all. Verbatim is the
//!   faithful branch, not a stub.
//! - OSC 8 hyperlinks (`hyperlink.ts:24-39`) — `createHyperlink` falls back to
//!   the bare URL when `supportsHyperlinks()` is false, and the oracle (a
//!   non-TTY bun run, the environment parity is measured against) shows
//!   `[label](url)` rendering as just the `url`. That is the no-OSC8 branch,
//!   and it is what this ports; a hyperlinked-terminal branch needs an OSC 8
//!   emitter the port does not have yet.
//! - `linkifyIssueReferences` (`markdown.ts:289-308`) — gated on the same
//!   `supportsHyperlinks()`, so `owner/repo#123` stays plain text in the oracle
//!   environment too.
//! - strikethrough — `configureMarked` (`markdown.ts:27-33`) DISABLES the
//!   `del` tokenizer ("the model often uses ~ for approximate"), and the
//!   oracle pins `~~keep literal~~` emitting verbatim. Not parsing it is the
//!   parity choice, not an omission.
//! - Loose lists: a blank line between two items makes marked render the whole
//!   list loose, which drops ALL markers (oracle `loose_only_last`:
//!   `- a\n- b\n\n- c` → `"a\nb\nc"`) but KEEPS inline styling of each body
//!   (oracle5 `loose_with_bold`: `- a\n\n- **b**` → `"a\n<b>"`, bold present).
//!   One blank between items emits no separator row (marked swallows it into
//!   the item's raw); two or more collapse to exactly one (oracle5
//!   `list_then_blank_list`). A trailing blank before a following block emits
//!   one blank row like any other `space` token (oracle5
//!   `blank_inside_list_then_para`).
//! - Nested list indent: legacy COMPOUNDS it. `formatToken`'s `list_item`
//!   prefixes an item with `2×listDepth`, and then its PARENT item prefixes the
//!   child list's whole result with `2×(listDepth−1)` more — only the immediate
//!   parent's prefix lands on the item's first line. So depth `d` renders at
//!   `2d + 2(d−1)` = `0,2,6,10,14…`, NOT `2d` (oracle `deep_nested`: source
//!   `0,2,4,6` → output `0,2,6,10`; `tests/tty_residual_indent_probe.ts`
//!   confirms `0,2,6,10,14` for five levels). This port reproduces that formula
//!   ([`styled_rows`]); depth is `marked`'s list-nesting depth (`(source indent
//!   ÷ 2)`, floored and capped at 3 by [`list_item`]).

mod code_ink;
pub(in crate::tty) mod stream_fence;
mod table_cell;

use code_ink::CodeInk;
use stream_fence::{FirstLine, Lead};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use table_cell::{Cell as TableCell, CellLine};

pub(in crate::tty) fn file_code_line(
    ext: &str,
    line: &str,
    theme: &super::theme::Theme,
) -> Vec<Span<'static>> {
    let line = sanitize_markdown_text(line);
    match CodeInk::new(ext, theme) {
        Some(ink) => ink.line(&line),
        None => vec![Span::raw(line.into_owned())],
    }
}

/// The block-level shapes `formatToken` branches on, as far as this port
/// distinguishes them: everything ends as a row of styled spans, and the
/// enum carries only the block facts that change a row's chrome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Block {
    /// Paragraph or text with no block chrome.
    Plain,
    /// Literal fenced code; retain whitespace when wrapping.
    Code,
    /// ATX or setext heading. `depth` is marked's own 1..=6. Legacy renders
    /// h1 `bold.italic.underline` (`markdown.ts:107-115`) and h2..h6 `bold`
    /// (`:116-135`) — the style is already baked into the spans; the kind is
    /// recorded for the tests and for the blank row the token's second EOL
    /// puts after it.
    Heading(usize),
    /// Blockquote line (`markdown.ts:58-71`): the dim `▎ ` bar prefixes a row
    /// whose stripped content is non-blank (`:68`); a blank inner line
    /// passes through unstyled, so `bar` is false there.
    Quote { bar: bool },
    /// List line. `Some(marker)` is the `- `/`N. ` text with its `2×depth`
    /// indent prefix already applied (`markdown.ts:176-204`); `None` is a
    /// loose-list or continuation line, which legacy leaves unmarked (oracle
    /// `loose_only_last` → `"a\nb\nc"`, `tight_multiline_item` →
    /// `"- a\nb\n- c"`).
    Item(Option<String>),
}

/// One block row: the block kind plus the styled spans of its body, with
/// heading/quote/emphasis styling already resolved but no list/quote chrome
/// prefix. `spans` never contains a `\n` — one row is one terminal row
/// before the message renderer fits it to the available columns.
#[derive(Clone, Debug)]
pub(crate) struct StyledRow {
    pub block: Block,
    pub spans: Vec<Span<'static>>,
}

/// `MD_SYNTAX_RE` / `hasMarkdownSyntax` (`Markdown.tsx:31-36`):
/// `[#*`|[>\-_~]|\n\n|^\d+\. |\n\d+\. `. Legacy skips the lexer entirely when
/// the text contains none of `#*`|[>-_~`, no blank line, and no `N. ` list
/// opener — a plain sentence then renders as one paragraph with zero parsing.
/// The transcript's fast path keeps every pre-existing plain-text byte path
/// untouched.
///
/// The two differences from a literal transcription, both stated rather than
/// hidden:
/// * the `N. ` arm requires BOTH the dot AND the following space (legacy's
///   pattern is `\d+\. `), so `1)` and `1.` are NOT syntax and a bare
///   `1) paren` fast-paths to itself. An earlier version accepted `N)` and
///   omitted the space, which lexed `1) paren` and rewrote it to `1. paren`
///   (legacy shows `1) paren` — the r99 composed comparison caught it).
/// * this port scans the WHOLE text, whereas the component samples the first
///   500 characters (`Markdown.tsx:35`). The full scan is a strict superset,
///   so it only ever routes MORE text through the lexer, never less; the
///   paragraph output is identical for both, so the superset is safe.
pub(crate) fn message_has_syntax(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        has_markdown_syntax(line)
            || trimmed.starts_with("+ ")
            || trimmed.starts_with('=') && trimmed.bytes().all(|b| b == b'=')
    })
}

pub(crate) fn has_markdown_syntax(text: &str) -> bool {
    if text.contains(['#', '*', '`', '|', '[', '>', '-', '_', '~']) {
        return true;
    }
    if text.contains("\n\n") {
        return true;
    }
    let bytes = text.as_bytes();
    // `^\d+\. ` at offset 0 or `\n\d+\. ` at any line start.
    std::iter::once(0)
        .chain(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        )
        .any(|start| {
            let digits = bytes[start..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            digits > 0
                && bytes.get(start + digits) == Some(&b'.')
                && bytes.get(start + digits + 1) == Some(&b' ')
        })
}

/// The `codespan` colour: theme key `permission` (`markdown.ts:90` →
/// `color('permission', theme)`).
///
/// The scanner also serves previews and tests that carry no `Theme`; for those
/// the fallback resolves the same token from the `dark-ansi` palette the SGR-94
/// oracle measured, rather than hardcoding a ratatui [`Color`]. The themed chat
/// path passes the session theme through so a light or extended palette paints
/// its own `permission` value.
pub(crate) fn codespan_style() -> Style {
    codespan_style_for(None)
}

fn codespan_style_for(theme: Option<&super::theme::Theme>) -> Style {
    theme
        .and_then(|theme| theme.style("permission"))
        .unwrap_or_else(codespan_fallback)
}

fn codespan_fallback() -> Style {
    static FALLBACK: std::sync::OnceLock<Style> = std::sync::OnceLock::new();
    *FALLBACK.get_or_init(|| {
        super::theme::Theme::from_name("dark-ansi")
            .style("permission")
            .unwrap_or_default()
    })
}

/// The blockquote bar's style: `chalk.dim(BLOCKQUOTE_BAR)`
/// (`markdown.ts:64`), the character U+258E from
/// `src/constants/figures.ts:34`. The bar is the theme's `subtle` token plus
/// `DIM`, matching the chat decorator in `ui/messages.rs`.
pub(crate) const QUOTE_BAR: char = '\u{258e}';

pub(crate) fn quote_bar_style(theme: &super::theme::Theme) -> Style {
    theme
        .style("subtle")
        .unwrap_or_default()
        .add_modifier(Modifier::DIM)
}

/// Inline pass over one logical line: escapes, codespans, links/images,
/// `***`/`**`/`*` emphasis. Mirrors the emission the oracle pinned; marked's
/// own inline tokenizer is a fixed-priority regex loop (`inlineTokens`) and
/// this scanner reproduces that priority for the styling shapes (codespan
/// before link before strong before em).
pub(crate) fn style_inline(text: &str) -> Vec<Span<'static>> {
    style_inline_with(text, None)
}

/// [`style_inline`] with the palette the codespan token resolves against. The
/// chat path passes the session theme; previews and the width-probe callers
/// pass `None` and get the preserved ANSI fallback.
fn style_inline_with(text: &str, theme: Option<&super::theme::Theme>) -> Vec<Span<'static>> {
    let text = sanitize_markdown_text(text);
    let characters: Vec<char> = text.chars().collect();
    style_inline_at(
        &characters,
        0,
        characters.len(),
        Style::default(),
        codespan_style_for(theme),
    )
}

fn style_inline_at(
    characters: &[char],
    start: usize,
    end: usize,
    inherited: Style,
    codespan: Style,
) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let mut index = start;
    while index < end {
        let character = characters[index];
        // Markdown escape: `\)` → `)` (`markdown.ts:270-272`; oracle
        // `escaped_stars`, `escape_bracket`).
        if character == '\\' && index + 1 < end && characters[index + 1].is_ascii_punctuation() {
            current.push(characters[index + 1]);
            index += 2;
            continue;
        }
        // Codespan: N backticks open, N close; content is literal and
        // whitespace-trimmed (`markdown.ts:88-91`; oracle `codespan` and the
        // double-backtick form keeping its inner backtick).
        if character == '`' {
            let run = count_run(characters, index, end);
            if let Some(close) = find_run(characters, index + run, end, '`', run) {
                let inner: String = characters[index + run..close].iter().collect();
                push_plain(&mut current, &mut spans, inherited);
                spans.push(Span::styled(
                    inner.trim().to_owned(),
                    inherited.patch(codespan),
                ));
                index = close + run;
                continue;
            }
        }
        // Link / image: `[label](url)` renders the URL through the no-OSC8
        // fallback (`markdown.ts:141-161` + `hyperlink.ts:30-32`; oracle
        // `link_label`, `link_bare_url`), `![alt](url)` renders the URL
        // (`markdown.ts:139-140`; oracle `image`), and `mailto:` renders just
        // the address (`markdown.ts:143-147`).
        if character == '[' || (character == '!' && characters.get(index + 1) == Some(&'[')) {
            let label_start = if character == '!' {
                index + 2
            } else {
                index + 1
            };
            if let Some(close) = find_char(characters, label_start, end, ']')
                && characters.get(close + 1) == Some(&'(')
                && let Some((url, url_end)) = parse_link_destination(characters, close + 2, end)
            {
                let shown = match url.strip_prefix("mailto:") {
                    Some(address) => address.to_owned(),
                    None => url,
                };
                push_plain(&mut current, &mut spans, inherited);
                spans.push(Span::styled(shown, inherited));
                index = url_end + 1;
                continue;
            }
        }
        // `***x***`: strong wrapped in em. The oracle's `bold_italic_star3`
        // emits `\u001b[3m\u001b[1m…\u001b[22m\u001b[23m`; ratatui styles are
        // an attribute set, so this lands as one `1;3` SGR run — the same
        // attributes, one byte order instead of chalk's nested pairs.
        if characters[index..end].starts_with(&['*', '*', '*']) {
            if let Some(close) = find_run(characters, index + 3, end, '*', 3) {
                push_plain(&mut current, &mut spans, inherited);
                let inner = style_inline_at(
                    characters,
                    index + 3,
                    close,
                    inherited
                        .patch(Style::default().add_modifier(Modifier::ITALIC))
                        .add_modifier(Modifier::BOLD),
                    codespan,
                );
                spans.extend(inner);
                index = close + 3;
                continue;
            }
        }
        // Strong: `**x**` / `__x__` (`markdown.ts:98-103`; oracle
        // `bold_italic_mixed`, `strong_underscore` — the `__` form requires
        // word boundaries, since `snake_case_word` and `a_b_c` emit plain).
        if (character == '*' || character == '_')
            && characters.get(index + 1) == Some(&character)
            && !(character == '_' && !word_boundary_at(characters, index))
        {
            let delimiter = character;
            let open = index + 2;
            if let Some(close) = find_run(characters, open, end, delimiter, 2)
                && close > open
                // `__` closes only before a non-word character: `a__b__c` is
                // not strong (marked's `___`-lookarounds).
                && (delimiter == '*'
                    || characters
                        .get(close + 2)
                        .is_none_or(|c| !c.is_alphanumeric()))
            {
                push_plain(&mut current, &mut spans, inherited);
                let inner = style_inline_at(
                    characters,
                    open,
                    close,
                    inherited.add_modifier(Modifier::BOLD),
                    codespan,
                );
                spans.extend(inner);
                index = close + 2;
                continue;
            }
        }
        // Em: `*x*` / `_x_` (`markdown.ts:92-97`; oracle `em_inside_word`
        // keeps `un_like_this` plain, `heading_with_em` styles inside a
        // heading; `snake_case_plain` pins the leading-boundary rule).
        if (character == '*' || character == '_')
            && !(character == '_' && !word_boundary_at(characters, index))
        {
            let delimiter = character;
            let open = index + 1;
            if let Some(close) = find_char(characters, open, end, delimiter)
                // The close must also sit at a word boundary for `_`.
                && (delimiter == '*'
                    || characters
                        .get(close + 1)
                        .is_none_or(|c| !c.is_alphanumeric()))
            {
                let inner_slice = &characters[open..close];
                // No empty content, and a lone delimiter never pairs with
                // the first character of a stronger run (`**`/`***` above).
                if !inner_slice.is_empty() && inner_slice[0] != delimiter {
                    push_plain(&mut current, &mut spans, inherited);
                    let inner = style_inline_at(
                        characters,
                        open,
                        close,
                        inherited.add_modifier(Modifier::ITALIC),
                        codespan,
                    );
                    spans.extend(inner);
                    index = close + 1;
                    continue;
                }
            }
        }
        current.push(character);
        index += 1;
    }
    push_plain(&mut current, &mut spans, inherited);
    spans
}

fn push_plain(current: &mut String, spans: &mut Vec<Span<'static>>, style: Style) {
    if !current.is_empty() {
        spans.push(Span::styled(std::mem::take(current), style));
    }
}

/// marked's `_` rules are word-boundary based (`_` must not have a word
/// character before/after it); `*` has no such restriction (`a*b*c` does
/// split — but that shape never occurs in the oracle corpus and marked's own
/// regex requires the opening `*` not to be followed by whitespace, which
/// this port enforces via the non-empty content rule).
fn word_boundary_at(characters: &[char], index: usize) -> bool {
    index == 0 || !characters[index - 1].is_alphanumeric()
}

fn count_run(characters: &[char], start: usize, end: usize) -> usize {
    let marker = characters[start];
    let mut count = 0;
    while start + count < end && characters[start + count] == marker {
        count += 1;
    }
    count
}

/// First position `>= from` at which `count` copies of `marker` start.
fn find_run(
    characters: &[char],
    from: usize,
    end: usize,
    marker: char,
    count: usize,
) -> Option<usize> {
    let mut index = from;
    while index + count <= end {
        if characters[index..index + count]
            .iter()
            .all(|c| *c == marker)
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn find_char(characters: &[char], from: usize, end: usize, marker: char) -> Option<usize> {
    (from..end).find(|&i| characters[i] == marker)
}

/// `marked`'s inline-link destination, measured rather than recalled.
///
/// Returns the destination and the index of the `)` that closes the link, or
/// `None` when the construct is not a link at all. The rule below was derived by
/// probing the bundled bun directly (`/tmp-r26-probe/link-title.ts` and
/// `link-boundary.ts`), because the previous rule — "everything up to the first
/// `)`" — is strictly more permissive than marked and diverges on ordinary valid
/// markdown. Measured:
///
/// | source | marked |
/// |---|---|
/// | `[a](https://x.test)` | link, href `https://x.test` |
/// | `[a](https://x.test "Title")` | link, href `https://x.test`, title `Title` |
/// | `[a](<https://x.test/a b>)` | link, href `https://x.test/a b` |
/// | `[m](mailto:[email protected])` | **text** — not a link |
/// | `[m](http://x.test/a b)` | **text** for the `[...](` part; the `link` token marked reports there comes from GFM autolinking the bare URL, which this port deliberately does not do |
///
/// So: an angle-bracketed destination may contain spaces; otherwise the
/// destination ends at the first whitespace or `)`; an optional title (`"..."`,
/// `'...'` or `(...)`) may follow after whitespace; and `)` must close the link
/// there or there is no link.
///
/// Two consequences worth naming, both of which the old rule got wrong:
/// `[a](url "Title")` rendered as `url "Title"` — a title swallowed into the URL
/// on ordinary valid markdown — and a destination containing a space was treated
/// as a link, which is exactly the `link_mailto_image` oracle case.
fn parse_link_destination(
    characters: &[char],
    start: usize,
    end: usize,
) -> Option<(String, usize)> {
    if characters.get(start) == Some(&'<') {
        let close = find_char(characters, start + 1, end, '>')?;
        if characters.get(close + 1) != Some(&')') {
            return None;
        }
        return Some((characters[start + 1..close].iter().collect(), close + 1));
    }
    let mut cursor = start;
    while cursor < end && !characters[cursor].is_whitespace() && characters[cursor] != ')' {
        cursor += 1;
    }
    let url: String = characters[start..cursor].iter().collect();
    while cursor < end && characters[cursor].is_whitespace() {
        cursor += 1;
    }
    // A title is recognised only from its opener, so the gap needs no trimming
    // and `)` reaching here simply means "no title".
    let closer = match characters.get(cursor) {
        Some('"') => Some('"'),
        Some('\'') => Some('\''),
        Some('(') => Some(')'),
        _ => None,
    };
    if let Some(closer) = closer {
        let close = find_char(characters, cursor + 1, end, closer)?;
        cursor = close + 1;
        while cursor < end && characters[cursor].is_whitespace() {
            cursor += 1;
        }
    }
    if characters.get(cursor) != Some(&')') {
        return None;
    }
    Some((url, cursor))
}

/// `getListNumber` (`markdown.ts:347-359`), in the port's own depth units:
/// one nesting level of markdown (2 source columns) is one `listDepth` step
/// up in legacy, so depth 0 digits, depth 1 letters, depth 2 roman, depth 3+
/// digits again (legacy's `default` arm is reached at its `listDepth` 4,
/// which is source indent 6 = this port's depth 3 — oracle3 `deep_nested`
/// shows a bullet at that level, and ordered lists there print digits).
fn list_number(depth: usize, number: u32) -> String {
    match depth {
        0 => number.to_string(),
        1 => number_to_letter(number),
        2 => number_to_roman(number),
        _ => number.to_string(),
    }
}

fn number_to_letter(mut n: u32) -> String {
    let mut result = String::new();
    while n > 0 {
        n -= 1;
        result.insert(0, char::from(b'a' + (n % 26) as u8));
        n /= 26;
    }
    result
}

fn number_to_roman(mut n: u32) -> String {
    const VALUES: [(u32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut result = String::new();
    for (value, numeral) in VALUES {
        while n >= value {
            result.push_str(numeral);
            n -= value;
        }
    }
    result
}

/// Lex one assistant/thinking entry body into block rows — the same shapes
/// `Markdown.tsx` + `formatToken` produce, with styles carried as ratatui
/// `Style` instead of chalk's ANSI. Wrapping and viewport fitting stay in
/// `ui::transcript_rows`; this function is pure text-in, styled-rows-out.
///
/// Tables lay out against [`TABLE_ASSUMED_TERMINAL_WIDTH`]; a caller that knows
/// the real room uses [`styled_rows_at_width`] (see the module header).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn styled_rows(text: &str) -> Vec<StyledRow> {
    styled_rows_at_width(text, TABLE_ASSUMED_TERMINAL_WIDTH)
}




 

/// [`styled_rows`] with the terminal width a table's column geometry is
/// computed against — `MarkdownTable.tsx:81` reads it from `useTerminalSize()`.
/// Every non-table row is width-independent, so the width only changes where a
/// table's cells wrap and whether it falls back to the vertical format.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn styled_rows_at_width(text: &str, terminal_width: usize) -> Vec<StyledRow> {
    parse_rows(text, terminal_width, None, Lead::default())
}

/// Chat presentation shares the block scanner with previews, but uses theme colors
/// and keeps list and rule boundaries intact instead of emulating ANSI token glue.
pub(crate) fn message_rows(
    text: &str,
    terminal_width: usize,
    theme: &super::theme::Theme,
) -> Vec<StyledRow> {
    message_tail_rows(text, terminal_width, theme, Lead::default())
}

pub(in crate::tty) fn message_tail_rows(
    text: &str,
    terminal_width: usize,
    theme: &super::theme::Theme,
    lead: Lead,
) -> Vec<StyledRow> {
    parse_rows(text, terminal_width, Some(theme), lead)
}

fn parse_rows(
    text: &str,
    terminal_width: usize,
    theme: Option<&super::theme::Theme>,
    lead: Lead,
) -> Vec<StyledRow> {
    let text = sanitize_markdown_text(text);
    let text = text.as_ref();
    let mut rows: Vec<StyledRow> = Vec::new();
    if lead.first.is_none()
        && lead.fence.is_none()
        && !has_markdown_syntax(text)
        && !(theme.is_some() && message_has_syntax(text))
    {
        // Legacy fast path (`Markdown.tsx:42-53`): a single plain paragraph,
        // zero inline scanning — which is also what keeps every existing
        // plain-text transcript assertion byte-identical through this module.
        // The component then renders the paragraph `nonTableContent.trim()`
        // (`Markdown.tsx:139`): the whole block's EDGE whitespace goes, but
        // mid-text whitespace survives (so `"one  \ntwo"` keeps its two
        // trailing spaces, oracle-free property of the skip-marked branch).
        for line in text.trim().split('\n') {
            rows.push(StyledRow {
                block: Block::Plain,
                spans: if line.is_empty() {
                    Vec::new()
                } else {
                    vec![Span::styled(line.to_owned(), Style::default())]
                },
            });
        }
        trim_edge_blanks(&mut rows);
        return rows;
    }
    
                                                          
    let lines: Vec<&str> = text.split('\n').collect();
    let mut index = 0usize;
    let mut previous_blank = true;
    // A cut inside a source line must not turn its retained suffix into a new block marker.
    if let (Some(first), Some(&fragment)) = (lead.first, lines.first()) {
        index = 1;
        match first {
            FirstLine::Plain if !fragment.is_empty() => {
                rows.push(StyledRow {
                    block: Block::Plain,
                    spans: style_inline_with(fragment, theme),
                });
                previous_blank = false;
            }
            FirstLine::Code(fence) if !fragment.is_empty() => {
                let ink = theme.and_then(|t| CodeInk::new(fence.lang, t));
                rows.push(fenced_row(fragment, ink.as_ref()));
            }
            _ => {}
        }
    }
    if let Some(fence) = lead.fence {
        let ink = theme.and_then(|t| CodeInk::new(fence.lang, t));
        index = fenced_body(
            &lines,
            index,
            fence.marker,
            fence.len,
            ink.as_ref(),
            &mut rows,
        );
        previous_blank = true;
    }
    // An `hr` emitted its `---` without a terminating EOL, so the next
    // paragraph's text glues onto the hr row and a blank run after the hr is
    // consumed as its terminator (`markdown.ts:137-138`; oracles
    // `hr_then_text`, `horizontal_rule`).
    let mut hr_open = false;
    while index < lines.len() {
        let line = lines[index];
        let blank = line.trim().is_empty();
        // marked's `table` block token — and the sequence of `space` tokens a
        // table is separated from its neighbours by — is only ever a TOP-LEVEL
        // element here (`Markdown.tsx:143-151`). Parsing up front keeps the
        // open-`hr` glue below from swallowing a table's header line: an `hr`
        // token emits `---` with no EOL, which joins *text*, and a table is not
        // text — it flushes the pending string first (oracle2 `md:hr_then_table`
        // shows the blank row the flush leaves).
        let table = parse_table(&lines, index);
        if hr_open {
            if blank {
                // This blank run IS the hr's line terminator.
                hr_open = false;
                index += 1;
                previous_blank = true;
                continue;
            }
            // Only a plain paragraph line glues onto the open hr. A heading,
            // fence, quote or list opens its own block in marked — legacy
            // would still glue raw text there, and that divergence is
            // recorded in the module header, not hidden in code.
            let paragraph_successor = atx_heading(line).is_none()
                && fence_marker(line).is_none()
                && html_block_start(line).is_none()
                && !line.trim_start().starts_with('>')
                && list_item(line).is_none();
            if table.is_none()
                && paragraph_successor
                && let Some(last) = rows.last_mut()
                && matches!(last.block, Block::Plain)
                && last.spans.len() == 1
                && last.spans[0].content == "---"
            {
                last.spans.extend(style_inline_with(line.trim(), theme));
                hr_open = false;
                index += 1;
                previous_blank = false;
                continue;
            }
            hr_open = false;
        }
        // Fenced code: verbatim until a matching fence at least as long;
        // an unclosed fence runs to the block's end (`Markdown.tsx:179`,
        // oracle `fence_unclosed`, `code_fenced` — no SGR bytes, and
        // `code_no_lang` pins the two-space hard-break trailing whitespace
        // surviving inside code).
        if let Some((marker, length)) = fence_marker(line) {
            let lang = line.trim_start()[length..].trim();
            let ink = theme.and_then(|t| CodeInk::new(lang, t));
            // Chat path: show language label as a separate row for discoverability
            if theme.is_some()
                && let Some(lang) = code_ink::canonical_language(lang)
            {
                let label_style = theme
                    .and_then(|t| t.style("subtle"))
                    .unwrap_or_default()
                    .add_modifier(Modifier::ITALIC);
                // A descriptive label is chrome, not content: on a narrow
                // frame it must not wrap into a column of stray `┌`, `─`, and
                // language letters. One truncated row keeps the opener's
                // height stable for the live band and the committed view.
                let label = super::truncate_to_width(&format!("┌─ {lang}"), terminal_width.max(1));
                rows.push(StyledRow {
                    block: Block::Plain,
                    spans: vec![Span::styled(label, label_style)],
                });
            }
            index = fenced_body(&lines, index + 1, marker, length, ink.as_ref(), &mut rows);
            previous_blank = true;
            continue;
        }
        // HTML block: marked emits the block's raw text as one token, so none
        // of the Markdown-looking lines inside it (headings, emphasis, table
        // delimiters, fences) are interpreted. Type-1/2/3/4/5 blocks run to
        // their own terminator; type-6 block tags run to the next blank line.
        if let Some(end) = html_block_start(line) {
            loop {
                let raw = lines[index];
                rows.push(StyledRow {
                    block: Block::Plain,
                    spans: vec![Span::raw(raw.to_owned())],
                });
                index += 1;
                if html_block_ends(raw, end) {
                    break;
                }
                if index >= lines.len() {
                    break;
                }
                if end == HtmlBlockEnd::BlankLine
                    && lines.get(index).is_none_or(|next| next.trim().is_empty())
                {
                    break;
                }
            }
            previous_blank = true;
            continue;
        }
        // ATX heading.
        if let Some(depth) = atx_heading(line) {
            let body = line
                .trim_start_matches(' ')
                .trim_start_matches('#')
                .trim_start_matches(' ')
                .trim_end_matches([' ', '#'])
                .to_owned();
            let style = heading_style(depth);
            rows.push(StyledRow {
                block: Block::Heading(depth),
                spans: patch_all(style_inline_with(&body, theme), style),
            });
            rows.push(blank_row());
            index += 1;
            previous_blank = true;
            continue;
        }
        // Setext heading: a `===` run converts the paragraph row built
        // directly above it (`markdown.ts` marked tokenizer; oracle
        // `setext_h1`), and a `--` run of 2+ does the same for h2 (oracle
        // `setext_h2`) — but only when that above-line is a non-blank
        // paragraph line, and for `-` only when the *previous source line*
        // was not blank (a blank above makes it an hr: oracle
        // `text_then_hr` → `"text\n\n---"`).
        if let Some(depth) = setext_depth(line, &rows, previous_blank) {
            if let Some(previous) = rows.last_mut() {
                let style = heading_style(depth);
                previous.spans = patch_all(std::mem::take(&mut previous.spans), style);
                previous.block = Block::Heading(depth);
            }
            rows.push(blank_row());
            index += 1;
            previous_blank = true;
            continue;
        }
        if is_hr(line) {
            // The `hr` token returns the literal `---` with NO trailing EOL
            // (`markdown.ts:137-138`), so it JOINS whatever follows
            // (oracle `hr_then_text`: `---\ntext` → `"---text"`), and a blank
            // line after it merely supplies the terminating newline — the
            // row that follows lands on the NEXT line, not one below it
            // (oracle `horizontal_rule`: `before\n\n---\n\nafter` →
            // `"before\n\n---\nafter"`, one gap, not two). Both effects are
            // carried by `hr_open`: the next paragraph merges into the hr
            // row, the next blank closes it without emitting.
            // A non-paragraph construct after an hr (list, quote) terminates
            // the open hr on its own row — legacy would glue text there too
            // (`---` + `- a` → `---- a`), and replicating the glue for
            // block-level successors is recorded as a simplification in the
            // module header, not hidden.
            let (rule, style) = theme.map_or_else(
                || ("---".to_owned(), Style::default()),
                |theme| {
                    (
                        "─".repeat(terminal_width.clamp(1, 32)),
                        theme.style("subtle").unwrap_or_default(),
                    )
                },
            );
            rows.push(StyledRow {
                block: Block::Plain,
                spans: vec![Span::styled(rule, style)],
            });
            hr_open = theme.is_none();
            index += 1;
            previous_blank = false;
            continue;
        }
        // Blockquote (`markdown.ts:58-71`): the inner paragraph renders
        // italic, the `▎ ` bar is dim, and a blank inner line passes through
        // with no bar (oracle `blockquote`, `quote_lazy`). A lazy continuation
        // line (no `>` marker) is folded into this quote's paragraph by the
        // run below.
        if let Some((quote_depth, body)) = quote_body(line) {
            let body = body.to_owned();
            if body.trim().is_empty() {
                rows.push(StyledRow {
                    block: Block::Quote { bar: false },
                    spans: Vec::new(),
                });
            } else {
                let italic = Style::default().add_modifier(Modifier::ITALIC);
                let mut spans = patch_all(style_inline_with(&body, theme), italic);
                if let Some(bar) = nested_quote_bar(quote_depth, theme) {
                    spans.insert(0, bar);
                }
                rows.push(StyledRow {
                    block: Block::Quote { bar: true },
                    spans,
                });
            }
            index += 1;
            previous_blank = false;
            // A table whose header line comes IMMEDIATELY after a quoted line
            // with content belongs to the blockquote's own token: `marked`
            // nests it (`blockquote > [paragraph, table]`), so
            // `Markdown.tsx:143-151` — which routes only TOP-LEVEL `table`
            // tokens — cannot hand it to `<MarkdownTable>` and it falls through
            // to [`format_token_table_lines`] behind the bar. A bare `>` line
            // or a blank before the header ends the quote instead, and marked
            // then lexes a top-level table, pinned by the test
            // `a_blank_or_bare_marker_line_makes_the_table_top_level_again`.
            if !body.trim().is_empty()
                && !lines[index..]
                    .first()
                    .is_some_and(|next| next.trim().is_empty())
            {
                if let Some((token, next)) = parse_table(&lines, index) {
                    let italic = Style::default().add_modifier(Modifier::ITALIC);
                    for cells in format_token_table_lines(&token) {
                        let mut spans = patch_all(cells, italic);
                        if let Some(bar) = nested_quote_bar(quote_depth, theme) {
                            spans.insert(0, bar);
                        }
                        rows.push(StyledRow {
                            block: Block::Quote { bar: true },
                            spans,
                        });
                    }
                    index = next;
                }
            }
            // LAZY CONTINUATION. marked's blockquote tokenizer (`Le` in marked
            // 17.0.5) is `^( {0,3}> ?(paragraph|[^\n]*)(?:\n|$))+` — once the
            // quote is open, a following non-blank line that is NOT itself a
            // block start is folded into the quote's own paragraph with its `>`
            // optional. So `> quoted line\nsecond line` is ONE blockquote whose
            // paragraph text is `quoted line\nsecond line`, and legacy bars +
            // italicises BOTH rows (composed oracle `blockquote`: `▎ quoted
            // line`, `▎ second line of the quote`). `Markdown.tsx`'s shared
            // `Ansi` renders the paragraph's `\n` as a hard wrap, so each folded
            // source line is its own barred row. The run ends at a blank line or
            // EOF; a `> ` line, and every other block start (fence, hr, heading,
            // list, indented code), is excluded by the helper and handled by its
            // own branch on the next loop pass. Only a `>` line that CARRIED
            // text opens a paragraph to continue — a bare `>` line closes the
            // paragraph (matches `[^\n]*` matched empty), so no lazy run follows
            // it (`>\nb` must leave `b` a plain paragraph).
            if !body.trim().is_empty() {
                while index < lines.len() && is_lazy_quote_continuation(lines[index]) {
                    let italic = Style::default().add_modifier(Modifier::ITALIC);
                    let cont = lines[index].trim_start();
                    let mut spans = patch_all(style_inline_with(cont, theme), italic);
                    if let Some(bar) = nested_quote_bar(quote_depth, theme) {
                        spans.insert(0, bar);
                    }
                    rows.push(StyledRow {
                        block: Block::Quote { bar: true },
                        spans,
                    });
                    index += 1;
                }
            }
            continue;
        }
        // List block: collect the run of item lines plus blank lines
        // *between* items, then decide loose once. A list with any blank line
        // between two items is loose: every marker drops (oracle
        // `loose_only_last`) while bodies keep their inline styling (oracle5
        // `loose_with_bold`). Blank runs between items emit one separator row
        // only at 2+ blanks (oracle5 `list_then_blank_list` vs
        // `loose_only_last`); a trailing blank run emits one row, like the
        // `space` token that stands before the block that follows it (oracle5
        // `blank_inside_list_then_para`). Tight items keep markers and
        // styling (oracle `list_with_bold`).
        if list_item(line).is_some() {
            let mut block: Vec<(usize, ItemMarker, String, usize)> = Vec::new();
            let mut loose = false;
            let mut blank_run = 0usize;
            while index < lines.len() {
                if lines[index].trim().is_empty() {
                    if block.is_empty() {
                        break;
                    }
                    blank_run += 1;
                    index += 1;
                    continue;
                }
                match parse_list_marker(
                    lines[index],
                    lines[index].len() - lines[index].trim_start().len(),
                ) {
                    Some((indent, marker, body)) => {
                        if blank_run > 0 && !block.is_empty() {
                            loose = true;
                        }
                        block.push((indent, marker, body, blank_run));
                        blank_run = 0;
                        index += 1;
                    }
                    None => break,
                }
            }
            let mut counters: Vec<u32> = Vec::new();
            for (indent, marker, body, gap_before) in block.iter() {
                if *gap_before >= 2 || (theme.is_some() && *gap_before != 0) {
                    rows.push(blank_row());
                }
                let depth = (indent / 2).min(3);
                let marker_text = if loose && theme.is_none() {
                    None
                } else {
                    let shown = match marker {
                        ItemMarker::Bullet => "- ".to_owned(),
                        ItemMarker::Ordered(first) => {
                            // Per-depth numbering, like marked's own
                            // `token.start + index` per list token: the first
                            // item at a fresh depth seeds its counter with
                            // the author's number, a repeat increments, and
                            // dropping back a level truncates the deeper
                            // levels away.
                            let number = if depth >= counters.len() {
                                while counters.len() < depth {
                                    counters.push(1);
                                }
                                counters.push(*first);
                                *first
                            } else {
                                counters.truncate(depth + 1);
                                counters[depth] += 1;
                                counters[depth]
                            };
                            format!("{}. ", list_number(depth, number))
                        }
                    };
                    // Legacy's indent COMPOUNDS, it does not scale linearly.
                    // `formatToken(list_item)` (`markdown.ts:176-182`) prefixes
                    // the item with `2*listDepth` spaces, then its PARENT item
                    // (depth-1) puts the child list's whole result into its own
                    // `.map`, prefixing it with `2*(listDepth-1)` more. Only the
                    // immediate parent's prefix lands on the item's first line,
                    // so item depth d renders at `2d + 2(d-1)` = `0,2,6,10,14…`
                    // — NOT `2d` (`0,2,4,6`). Measured directly against the real
                    // `formatToken` on a hand-built `a>b>c>d` token tree
                    // (`tests/tty_residual_indent_probe.ts`: `four_deep` =
                    // `0,2,6,10,14`, and `multi_d2` shows the depth-2 sibling
                    // back at 4 when the depth-3 item is gone).
                    let mut lead = "  ".repeat(depth);
                    if theme.is_none() {
                        lead.push_str(&"  ".repeat(depth.saturating_sub(1)));
                    }
                    Some(format!("{lead}{shown}"))
                };
                rows.push(StyledRow {
                    block: Block::Item(marker_text),
                    spans: style_inline_with(body, theme),
                });
            }
            // The blank run that ended the block (if any) still needs its
            // separator before whatever line comes next.
            previous_blank = blank_run > 0;
            if blank_run >= 1 {
                rows.push(blank_row());
            }
            continue;
        }
        // marked's `table` token: `Markdown.tsx:144-146` pulls it out of the
        // running text and renders `MarkdownTable` in its own element. Elements
        // sit in a `gap: 1` column (`Markdown.tsx:164`) and the text either
        // side is flushed through `.trim()` (`:139`), so exactly one blank row
        // separates the grid from its neighbours however many blank source
        // lines the table's `raw` swallowed (oracle2 `md:para_notable`,
        // `md:table_then_table`, `md:table_many_blanks`).
        if let Some((token, next)) = table {
            if !rows.is_empty() && !rows.last().is_some_and(is_blank_row) {
                rows.push(blank_row());
            }
            rows.extend(table_rows(&token, terminal_width));
            rows.push(blank_row());
            index = next;
            previous_blank = true;
            continue;
        }
        if blank {
            // marked lexes a run of blank lines as ONE `space` token, and
            // `space` emits one EOL (`markdown.ts:189-190`) — oracle
            // `two_blank_para`: four newlines between `a` and `b` render as
            // `"a\n\nb"`. So consecutive blanks collapse to one blank row;
            // the heading's own trailing blank row stays separate because
            // the heading pushed it before this run began.
            if !rows
                .last()
                .is_some_and(|row| row.spans.is_empty() && row.block == Block::Plain)
            {
                rows.push(blank_row());
            }
            index += 1;
            previous_blank = true;
            continue;
        }
        // Indented code block: 4+ spaces (or a tab) at a block boundary,
        // where the line is not a quote marker, list item, or fence — the
        // checks above already consumed those. The run continues over
        // blank/indented lines and ends at the first unindented non-blank
        // line; bodies emit verbatim with the indent shaved, and NO inline
        // styling (oracle `tabs_line`: the tab does not survive as markup).
        if previous_blank && is_indented_code(line) {
            while index < lines.len() {
                let code_line = lines[index];
                if code_line.trim().is_empty() {
                    // Blank lines inside the code block would be trimmed by
                    // the token's own `.trim()` in marked; stop if the next
                    // real line is unindented, else keep the run's blank.
                    let next = lines[index + 1..]
                        .iter()
                        .find(|next| !next.trim().is_empty());
                    if next.is_some_and(|next| !is_indented_code(next)) {
                        break;
                    }
                    index += 1;
                    continue;
                }
                if !is_indented_code(code_line) {
                    break;
                }
                let body = indented_code_body(code_line);
                rows.push(StyledRow {
                    block: Block::Plain,
                    spans: if body.is_empty() {
                        Vec::new()
                    } else {
                        vec![Span::styled(body.to_owned(), Style::default())]
                    },
                });
                index += 1;
            }
            previous_blank = true;
            continue;
        }
        // Paragraph line. Legacy joins a paragraph's tokens with soft breaks
        // as plain newlines (oracle `para_hardbreak`: the two-space hard
        // break collapses to `one\ntwo`), and marked trims the paragraph's
        // leading indentation (`tabs_line`). Each source line is its own row
        // here; the row builder's wrapping is the terminal-side equivalent of
        // Ink's own wrapping of the joined paragraph.
        rows.push(StyledRow {
            block: Block::Plain,
            spans: style_inline_with(line.trim(), theme),
        });
        index += 1;
        previous_blank = false;
    }
    trim_edge_blanks(&mut rows);
    rows
}

fn fenced_body(
    lines: &[&str],
    mut index: usize,
    marker: u8,
    length: usize,
    ink: Option<&CodeInk<'_>>,
    rows: &mut Vec<StyledRow>,
) -> usize {
    while let Some(&line) = lines.get(index) {
        index += 1;
        if closes_fence(line, marker, length) || (line.is_empty() && index == lines.len()) {
            break;
        }
        rows.push(fenced_row(line, ink));
    }
    index
}

fn fenced_row(line: &str, ink: Option<&CodeInk<'_>>) -> StyledRow {
    StyledRow {
        block: Block::Code,
        spans: if let Some(ink) = ink {
            ink.line(line)
        } else if line.is_empty() {
            Vec::new()
        } else {
            vec![Span::raw(line.to_owned())]
        },
    }
}

fn blank_row() -> StyledRow {
    StyledRow {
        block: Block::Plain,
        spans: Vec::new(),
    }
}

/// `applyMarkdown` ends with `.trim()` (`markdown.ts:46`): blank rows at
/// either end of the whole block are dropped (oracle `"\ntext\n"` → `"text"`;
/// `empty_text`/`spaces_only` → `""`).
fn trim_edge_blanks(rows: &mut Vec<StyledRow>) {
    while rows
        .last()
        .is_some_and(|row| row.spans.is_empty() && row.block == Block::Plain)
    {
        rows.pop();
    }
    while rows
        .first()
        .is_some_and(|row| row.spans.is_empty() && row.block == Block::Plain)
    {
        rows.remove(0);
    }
}

enum ItemMarker {
    Bullet,
    /// marked's `token.start` — the author's own first number (`3. x` starts
    /// at 3; oracle `ordered_start_5`; `nested_ordered` pins depth-2 letters).
    Ordered(u32),
}

fn list_item(line: &str) -> Option<(usize, ItemMarker, String)> {
    let indent = line.len() - line.trim_start().len();
    // 4+ spaces of indent is an indented code block, not a list item, when
    // no list is already open (marked's block tokenizer order). This guard is
    // only for the BOUNDARY check that decides whether a list opens here; once
    // a list is open the block loop uses [`parse_list_marker`] directly, so an
    // over-indented item line is absorbed rather than breaking the list (legacy
    // nests it — see the block loop).
    if indent >= 4 {
        return None;
    }
    parse_list_marker(line, indent)
}

/// The marker match itself, without the 4-space boundary guard.
fn parse_list_marker(line: &str, indent: usize) -> Option<(usize, ItemMarker, String)> {
    let rest = line.trim_start();
    // `*` and `+` open lists in marked (oracle `asterisk_list`, `plus_list` —
    // the rendered marker is always `- `). The `?` operator must NOT be used
    // here: it would return from the whole function on the first non-matching
    // bullet and leave `*`/`+` unrecognised.
    for bullet in ['-', '*', '+'] {
        if let Some(after) = rest.strip_prefix(bullet)
            && let Some(body) = after.strip_prefix(' ')
        {
            return Some((
                indent,
                ItemMarker::Bullet,
                strip_task_prefix(body).to_owned(),
            ));
        }
    }
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty()
        && let Some(after) = rest.get(digits.len()..digits.len() + 2)
        && (after == ". " || after == ") ")
    {
        let first = digits.parse::<u32>().unwrap_or(1).max(1);
        return Some((
            indent,
            ItemMarker::Ordered(first),
            strip_task_prefix(&rest[digits.len() + 2..]).to_owned(),
        ));
    }
    None
}

/// marked's task-list checkbox (`listIsTask` / `listReplaceTask`, marked
/// 17.0.5): a leading `[ ]` / `[x]` / `[X]` followed by one or more spaces and
/// a non-space is stripped from the item's content BEFORE its inline tokens are
/// lexed, so `- [ ] todo` renders as `- todo` — not `- [ ] todo` (composed
/// oracle `task_list`). A `[ ]` with no following non-space is NOT a task
/// (`\S` in the pattern) and stays literal.
fn strip_task_prefix(body: &str) -> &str {
    let bytes = body.as_bytes();
    if bytes.len() < 4 || bytes[0] != b'[' || bytes[2] != b']' {
        return body;
    }
    if !matches!(bytes[1], b' ' | b'x' | b'X') {
        return body;
    }
    let after = &body[3..];
    let spaces = after.len() - after.trim_start_matches(' ').len();
    if spaces == 0 {
        return body;
    }
    let rest = &after[spaces..];
    // marked's `listIsTask` requires a following non-space (`\S`), so `[ ]`
    // with trailing spaces but NO content is not a task and stays literal. (In
    // practice marked `trimEnd`s the item text first, so `- [ ] ` never reaches
    // here with `rest` empty, but keep the guard so the port cannot strip a
    // checkbox marked would leave.)
    if rest.is_empty() {
        return body;
    }
    rest
}

fn heading_style(depth: usize) -> Style {
    if depth <= 1 {
        Style::default()
            .add_modifier(Modifier::BOLD)
            .add_modifier(Modifier::ITALIC)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}

fn patch_all(spans: Vec<Span<'static>>, style: Style) -> Vec<Span<'static>> {
    spans
        .into_iter()
        .map(|span| {
            let content = span.content.into_owned();
            Span::styled(content, span.style.patch(style))
        })
        .collect()
}

/// `#{1,6}` + a space; up to three leading spaces are allowed (oracle
/// `heading indented`). A run of 7+ `#` is not a heading.
fn atx_heading(line: &str) -> Option<usize> {
    let trimmed = line.strip_prefix(' ').unwrap_or(line);
    let trimmed = trimmed.strip_prefix(' ').unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix(' ').unwrap_or(trimmed);
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        Some(hashes)
    } else {
        None
    }
}

fn fence_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    (line.len() - trimmed.len() <= 3).then_some(trimmed)
}

fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let trimmed = fence_line(line)?;
    let marker = *trimmed.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let length = trimmed.bytes().take_while(|byte| *byte == marker).count();
    (length >= 3 && (marker != b'`' || !trimmed[length..].contains('`')))
        .then_some((marker, length))
}

fn closes_fence(line: &str, marker: u8, minimum_length: usize) -> bool {
    fence_line(line).is_some_and(|line| {
        let fence = line.trim_end_matches([' ', '\t']);
        fence.len() >= minimum_length && fence.bytes().all(|byte| byte == marker)
    })
}

/// A `===`/`---` underline converts the paragraph row built directly above
/// it into a heading, marked's rule as the oracle pins it (`setext_h1`:
/// `Title\n=====`; `setext_h2`: `Title\n-----`). A single `-` is the list
/// tokenizer's empty-list marker, so the underline needs at least two; a
/// three-dash line after a blank is an hr, which `previous_blank` distinguishes
/// from the paragraph case. `=` under anything renders nothing in the oracle's path
/// except under text, and `---` under a *blank* line is an hr, which the
/// caller checks next — `previous_blank` distinguishes them.
fn setext_depth(line: &str, rows: &[StyledRow], previous_blank: bool) -> Option<usize> {
    let trimmed = line.trim();
    let marker = trimmed.chars().next()?;
    if !matches!(marker, '=' | '-')
        || trimmed.chars().count() < if marker == '-' { 2 } else { 1 }
        || !trimmed.chars().all(|c| c == marker)
    {
        return None;
    }
    if previous_blank {
        return None;
    }
    let last = rows.last()?;
    if matches!(last.block, Block::Plain) && !last.spans.is_empty() {
        Some(if marker == '=' { 1 } else { 2 })
    } else {
        None
    }
}

/// marked's indented `code` block: 4+ leading spaces (or a tab) at a block
/// boundary, continuing over deeper-indented and blank lines, emitted
/// verbatim with its indent shaved to zero (`markdown.ts:72-87` with
/// `highlight = null`). The oracle's `tabs_line` cannot distinguish this from
/// a paragraph (both emit the trimmed text), but the block tokenizer order
/// (code before paragraph) means markdown characters inside an indented run
/// never get styled — so this must be checked before the paragraph fallback.
fn is_indented_code(line: &str) -> bool {
    line.starts_with("    ") || line.starts_with('\t')
}

/// Consume every leading `>` marker on one line and return the nesting depth
/// with the remaining content. CommonMark permits up to three spaces before the
/// first marker; a tab or four spaces makes the line indented code instead.
fn quote_body(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if trimmed.is_empty() || line.len() - trimmed.len() > 3 || !trimmed.starts_with('>') {
        return None;
    }
    let mut depth = 0usize;
    let mut rest = trimmed;
    while let Some(after_marker) = rest.strip_prefix('>') {
        depth += 1;
        rest = after_marker.trim_start();
    }
    Some((depth, rest))
}

/// The extra bars for a nested quote. The first bar is supplied by the row's
/// `Block::Quote` chrome; each deeper marker is body content so it still reaches
/// the transcript without changing the block type every caller matches on.
fn nested_quote_bar(depth: usize, theme: Option<&super::theme::Theme>) -> Option<Span<'static>> {
    (depth > 1).then(|| {
        Span::styled(
            format!("{QUOTE_BAR} ").repeat(depth - 1),
            theme.map_or_else(Style::default, quote_bar_style),
        )
    })
}

/// Whether `line` is a LAZY CONTINUATION of an open blockquote: a non-blank
/// line that is not itself a block start, so marked folds it into the quote's
/// own paragraph (see the loop in [`styled_rows`]). Excludes every branch the
/// outer loop owns — a blank line, another `>` marker, a fence, an `hr`, an ATX
/// heading, a list item, and an indented code line — so those end the quote (or
/// start their own block) exactly as marked's block tokenizer does.
fn is_lazy_quote_continuation(line: &str) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    let t = line.trim_start();
    if t.starts_with('>') {
        return false;
    }
    if fence_marker(line).is_some()
        || is_hr(line)
        || atx_heading(line).is_some()
        || html_block_start(line).is_some()
    {
        return false;
    }
    if list_item(line).is_some() || is_indented_code(line) {
        return false;
    }
    true
}

/// The code token's own trimming (`token.text` after the tokenizer shaves 4
/// spaces / expands the tab): legacy hands the text verbatim to the renderer.
fn indented_code_body(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix('\t') {
        return rest;
    }
    line.strip_prefix("    ").unwrap_or(line)
}

/// A `---`/`***`/`___` run of 3+ on its own line (`hr` token; rendered as the
/// literal `---` by `markdown.ts:137-138` — oracle `horizontal_rule`).
fn is_hr(line: &str) -> bool {
    let compact: String = line.trim().chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && matches!(compact.chars().next(), Some('-' | '*' | '_'))
        && compact.chars().all(|c| Some(c) == compact.chars().next())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HtmlBlockEnd {
    BlankLine,
    Marker(&'static str),
    RawTag(&'static str),
}

/// CommonMark's type-6 block tag names. Inline tags (`span`, `b`, …) are not
/// block starts; a line carrying one keeps flowing through the inline scanner.
const HTML_BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// The HTML block forms the transcript must not let its inline scanner rewrite.
/// Type 1 raw-text tags and comment/processing/declaration/CDATA blocks run to
/// their terminator; type-6 block tags run to the next blank line. Up to three
/// leading spaces are allowed, exactly like the other block starters.
fn html_block_start(line: &str) -> Option<HtmlBlockEnd> {
    let trimmed = line.trim_start_matches(' ');
    if trimmed.is_empty() || line.len() - trimmed.len() > 3 {
        return None;
    }
    if trimmed.starts_with("<!--") {
        return Some(HtmlBlockEnd::Marker("-->"));
    }
    if trimmed.starts_with("<?") {
        return Some(HtmlBlockEnd::Marker("?>"));
    }
    if trimmed.starts_with("<![CDATA[") {
        return Some(HtmlBlockEnd::Marker("]]>"));
    }
    if trimmed.starts_with("<!")
        && trimmed
            .as_bytes()
            .get(2)
            .is_some_and(u8::is_ascii_uppercase)
    {
        return Some(HtmlBlockEnd::Marker(">"));
    }
    let after = trimmed.strip_prefix('<')?;
    let closing = after.starts_with('/');
    let after = after.strip_prefix('/').unwrap_or(after);
    let name_len = after
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        .count();
    if name_len == 0 {
        return None;
    }
    let name = &after[..name_len];
    let rest = &after[name_len..];
    let boundary = rest.is_empty()
        || rest.chars().next().is_some_and(|character| {
            character.is_ascii_whitespace() || matches!(character, '>' | '/')
        });
    if !boundary {
        return None;
    }
    if !closing {
        for (tag, terminator) in [
            ("script", "</script>"),
            ("pre", "</pre>"),
            ("style", "</style>"),
            ("textarea", "</textarea>"),
        ] {
            if name.eq_ignore_ascii_case(tag) {
                return Some(HtmlBlockEnd::RawTag(terminator));
            }
        }
    }
    HTML_BLOCK_TAGS
        .iter()
        .any(|tag| name.eq_ignore_ascii_case(tag))
        .then_some(HtmlBlockEnd::BlankLine)
}

fn html_block_ends(line: &str, end: HtmlBlockEnd) -> bool {
    match end {
        HtmlBlockEnd::BlankLine => line.trim().is_empty(),
        HtmlBlockEnd::Marker(marker) => line.contains(marker),
        HtmlBlockEnd::RawTag(tag) => contains_ascii_case_insensitive(line, tag),
    }
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    needle.is_empty()
        || (haystack.len() >= needle.len()
            && haystack
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle)))
}

/// Greedy word wrap over styled spans, the same break rule `wrap_words`
/// applies to plain transcript text: whitespace runs are preserved mid-line,
/// the run a line breaks at is consumed, and no line starts with stray
/// spaces.
///
/// A word wider than `room` is BROKEN mid-word, filling the row it lands on and
/// continuing on the next. That is Ink's default text wrap: `ink/dom.ts:370` is
/// `node.style?.textWrap ?? 'wrap'`, and `'wrap'` is
/// `wrapAnsi(text, maxWidth, { trim: false, hard: true })`
/// (`ink/wrap-text.ts:46-49`). The previous model emitted such a word whole on
/// its own line and left `trim_line` to cut it — which is `truncate`, not
/// `wrap`, and is measurably wrong: against the table oracle it produced one
/// 47-character row where legacy's composed screen has rows of 30 and 17.
/// The band uses Ink's ANSI wrapper; table cells use [`TableCell::wrap`].
///
/// A row's LEADING indent (the gap before its first token) is CONTENT, not a
/// separator, and is kept. Legacy proves it: `applyMarkdown` only `.trim()`s the
/// whole block's edges (`markdown.ts:29,47`), so an INTERIOR line's leading
/// spaces reach Ink verbatim, and Ink renders each `\n`-hard-wrapped line where
/// it starts. Measured by `tests/tty_leadprobe.ts`: `line one\n  line two` →
/// `  line two` (prose), `x \`y\`\n\`\`\`\n  a\n    b\n\`\`\`` → `  a` / `    b`
/// (code). Only the component's own single-line `Ansi`/quickmessage `.trim()`
/// drops a block's FIRST line's edge (`leading_indent_only` → `first line here`),
/// which `styled_rows` already applies per block, so it never reaches here as a
/// leading gap. Continuations of a row that WRAPS still start flush (probe
/// `long_indent_after_text`: a too-long indented line opens with its indent and
/// wraps its tail to column 0) — `wrapAnsi`'s `trim: false` rule.
pub(crate) fn wrap_styled(spans: &[Span<'static>], room: usize) -> Vec<Vec<Span<'static>>> {
    if room == 0 || spans.iter().all(|span| span.content.is_empty()) {
        return Vec::new();
    }
    // A span is the renderer's own style carrier; escape bytes in its content
    // are model/tool text, not formatting. Remove them before the ANSI bridge
    // below sees them, otherwise an OSC/CSI sequence would be re-interpreted as
    // styling or measured as visible columns.
    let spans = strip_ansi_spans(spans);
    if spans.iter().all(|span| span.content.is_empty()) {
        return Vec::new();
    }
    // Legacy Ink measures and breaks the *ANSI* string: `render-node-to-output`
    // turns each styled run into SGR-decorated text, then `wrap-text.ts` calls
    // `wrapAnsi(text, width, { trim: false, hard: true })` (Bun 1.4.0's native
    // implementation). Encoding the spans and replaying the oracle-pinned
    // wrapper is what makes the row breaks match, including trim:false's
    // separator-only rows, which the previous hand-rolled packer dropped.
    let ansi = spans_to_ansi(&spans);
    ansi_to_rows(&super::wrap::wrap(&ansi, room))
}

/// Chalk-shaped ANSI for a span list: one escape per attribute, so Bun's
/// single-code style tracker can close and reopen the active code at a break.
fn spans_to_ansi(spans: &[Span<'static>]) -> String {
    let mut out = String::new();
    for span in spans {
        let codes = super::ink::style_codes(super::colour::LEVEL_TRUECOLOR, span.style);
        for code in &codes {
            out.push_str(&code.code);
        }
        out.push_str(span.content.as_ref());
        for code in codes.iter().rev() {
            out.push_str(&code.end_code);
        }
    }
    out
}

/// Parse the wrapped ANSI text back into styled rows.
fn ansi_to_rows(text: &str) -> Vec<Vec<Span<'static>>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for line in text.split('\n') {
        // Ink's screen trims trailing blanks per row (`line.trimEnd()` in
        // `log-update.ts`), but the row itself still exists: a trim:false
        // separator row becomes a blank row and keeps the break accounting.
        let line = line.trim_end();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run = String::new();
        let mut style = Style::default();
        let mut run_style = style;
        let mut chars = line.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '\u{1b}' {
                flush_span(&mut spans, &mut run, run_style);
                if chars.peek() == Some(&'[') {
                    chars.next();
                    let mut body = String::new();
                    for next in chars.by_ref() {
                        if next == 'm' {
                            break;
                        }
                        body.push(next);
                    }
                    let params: Vec<i32> = body
                        .split(';')
                        .filter_map(|part| part.parse::<i32>().ok())
                        .collect();
                    apply_sgr(&mut style, &params);
                } else {
                    chars.next();
                }
                run_style = style;
                continue;
            }
            if style != run_style {
                flush_span(&mut spans, &mut run, run_style);
                run_style = style;
            }
            run.push(character);
        }
        flush_span(&mut spans, &mut run, run_style);
        rows.push(spans);
    }
    rows
}

fn flush_span(spans: &mut Vec<Span<'static>>, run: &mut String, style: Style) {
    if !run.is_empty() {
        spans.push(Span::styled(std::mem::take(run), style));
    }
}

fn apply_sgr(style: &mut Style, params: &[i32]) {
    let mut index = 0usize;
    while index < params.len() {
        let code = params[index];
        match code {
            0 => *style = Style::default(),
            1 => style.add_modifier.insert(Modifier::BOLD),
            2 => style.add_modifier.insert(Modifier::DIM),
            3 => style.add_modifier.insert(Modifier::ITALIC),
            4 => style.add_modifier.insert(Modifier::UNDERLINED),
            7 => style.add_modifier.insert(Modifier::REVERSED),
            9 => style.add_modifier.insert(Modifier::CROSSED_OUT),
            22 => {
                style.add_modifier.remove(Modifier::BOLD | Modifier::DIM);
            }
            23 => style.add_modifier.remove(Modifier::ITALIC),
            24 => style.add_modifier.remove(Modifier::UNDERLINED),
            27 => style.add_modifier.remove(Modifier::REVERSED),
            29 => style.add_modifier.remove(Modifier::CROSSED_OUT),
            30..=37 => style.fg = Some(named_colour(code - 30, false)),
            39 => style.fg = None,
            40..=47 => style.bg = Some(named_colour(code - 40, false)),
            49 => style.bg = None,
            90..=97 => style.fg = Some(named_colour(code - 90, true)),
            100..=107 => style.bg = Some(named_colour(code - 100, true)),
            38 | 48 => {
                let background = code == 48;
                match params.get(index + 1).copied() {
                    Some(5) => {
                        if let Some(value) = params.get(index + 2).copied() {
                            let colour = Color::Indexed(value.clamp(0, 255) as u8);
                            if background {
                                style.bg = Some(colour);
                            } else {
                                style.fg = Some(colour);
                            }
                            index += 2;
                        }
                    }
                    Some(2) => {
                        if let (Some(red), Some(green), Some(blue)) = (
                            params.get(index + 2).copied(),
                            params.get(index + 3).copied(),
                            params.get(index + 4).copied(),
                        ) {
                            let colour = Color::Rgb(
                                red.clamp(0, 255) as u8,
                                green.clamp(0, 255) as u8,
                                blue.clamp(0, 255) as u8,
                            );
                            if background {
                                style.bg = Some(colour);
                            } else {
                                style.fg = Some(colour);
                            }
                            index += 4;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        index += 1;
    }
}

fn named_colour(index: i32, bright: bool) -> Color {
    let base = match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        _ => Color::Gray,
    };
    if !bright {
        return base;
    }
    match base {
        Color::Black => Color::DarkGray,
        Color::Red => Color::LightRed,
        Color::Green => Color::LightGreen,
        Color::Yellow => Color::LightYellow,
        Color::Blue => Color::LightBlue,
        Color::Magenta => Color::LightMagenta,
        Color::Cyan => Color::LightCyan,
        _ => Color::White,
    }
}

fn spans_from_flat(flat: &[(char, Style)], runs: &[(usize, usize)]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (from, to) in runs {
        for (character, style) in &flat[*from..*to] {
            match spans.last_mut() {
                Some(last) if last.style == *style => {
                    last.content.to_mut().push(*character);
                }
                _ => spans.push(Span::styled(character.to_string(), *style)),
            }
        }
    }
    spans
}

// ---------------------------------------------------------------------------
// The live band's styled row type
// ---------------------------------------------------------------------------
//
// `LiveBand` in `tty.rs` renders a streamed answer as plain `String` rows:
// `styled_text_rows` (`tty.rs:9857`) wraps with `wrap_band_text`
// (`tty.rs:10569`), whose width measure is `band_width` (`tty.rs:10556`) =
// `Span::raw(text).width()`. That measure is unicode-width over the WHOLE
// string, so SGR bytes spliced into it are COUNTED — `ESC` is 0 columns but the
// `[1m` tail is 3. A styled answer fed to it therefore measures wider than it
// draws, wraps earlier, and returns MORE rows for the same content; `erase`
// (`tty.rs:10095`) walks back `self.visible = painted.len()` rows, so the extra
// row is scrollback the next paint eats.
//
// The fix is not "pass styled text to `wrap_band_text`" — it is wrap FIRST, on
// the plain characters, then attach styles to the already-wrapped rows. That is
// what [`wrap_styled`] does (it flattens to `(char, Style)` and measures with
// [`char_width`], never over a string), and what the two entry points below
// expose to `tty.rs`. Both guarantee the invariant the band's erase accounting
// depends on:
//
// > every returned row's total display width is `<= room`
//
// measured with `Span::width`, the same cell maths `band_width` uses — so a row
// this returns is a row the terminal does not soft-wrap.

/// A band row's body, styled. The band's `BandRow` cannot hold this today (its
/// `text` is a `String`); this is the type it would grow.
///
/// Kept as a plain `Vec` alias rather than a newtype so the eventual `BandRow`
/// change is `text: String` → `body: BandBody` with no wrapper churn in the
/// paint loops.
///
/// The `dead_code` allowance below is the delivered-but-unapplied window the
/// wiring diff in `NOTES.md` closes: `tty.rs` is out of this lane's write set,
/// so until that diff lands nothing outside the tests calls these functions.
#[allow(dead_code)]
pub(crate) type BandBody = Vec<Span<'static>>;

/// Wrap plain text into band rows: the drop-in replacement for
/// `wrap_band_text` (`tty.rs:10569`), returning styles instead of a flat string.
///
/// Every rule of `wrap_band_text` is reproduced — including its placement of an
/// over-long word — so swapping the callee does not move the row count for
/// plain text (pinned by `band_styled_rows_keeps_the_plain_row_count`):
///
/// - `room` is floored at 2, exactly as `wrap_band_text` does;
/// - all-blank text yields no rows;
/// - `\t` expands to four spaces and `\r` is dropped, the band's own rule (not
///   the table path's [`TAB_SIZE`]);
/// - one paragraph per `\n`; a blank paragraph earns one empty row;
/// - words split on `' '`, empty words dropped, so runs of spaces collapse to
///   one and a new row never starts with whitespace;
/// - a word wider than `room` first flushes the current line, then is cut at
///   the column boundary — never emitted overflowing, which is what keeps the
///   erase count right.
///
/// It does NOT lex markdown: the input is one plain paragraph run, styled
/// uniformly with `base`. A caller that has already lexed passes the
/// [`StyledRow`]s to [`band_styled_rows_from`].
#[allow(dead_code)]
pub(crate) fn band_styled_rows(text: &str, room: usize) -> Vec<BandBody> {
    band_styled_rows_with(text, room, Style::default())
}

/// [`band_styled_rows`] with a base style for the whole body — a thinking
/// answer's dim voice, for instance.
#[allow(dead_code)]
pub(crate) fn band_styled_rows_with(text: &str, room: usize, base: Style) -> Vec<BandBody> {
    let room = room.max(2);
    let normalized = text.replace('\t', "    ").replace('\r', "");
    if normalized.trim().is_empty() {
        return Vec::new();
    }
    // An answer is model output, and a model can emit a literal escape
    // sequence. `char_width` (like `band_width`) gives `ESC` zero columns but
    // gives the `[1m` tail one column each, so an unstripped row would measure
    // three cells wider than it draws — the exact failure this module exists to
    // avoid, arriving through the front door. Stripping here is what makes the
    // width invariant true for ARBITRARY input rather than only for text this
    // port styled itself.
    let mut rows: Vec<BandBody> = Vec::new();
    for paragraph in normalized.split('\n') {
        let paragraph: String = strip_ansi_chars(paragraph.chars().map(|c| (c, base)).collect())
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        if paragraph.trim().is_empty() {
            // A blank line inside a non-blank answer is structure (it separates
            // paragraphs), so it earns a row of its own — `wrap_band_text`'s
            // rule, and what keeps the row count identical.
            rows.push(Vec::new());
            continue;
        }
        // The row under construction, as styled characters, plus its running
        // visible width. `wrap_band_text` tracks the same two things; they are
        // per-character here only because the output carries styles.
        let mut line: Vec<StyledChar> = Vec::new();
        let mut line_width = 0usize;
        for word in paragraph.split(' ').filter(|word| !word.is_empty()) {
            let chars: Vec<StyledChar> = word.chars().map(|c| (c, base)).collect();
            let word_width = styled_width(&chars);
            if word_width > room {
                flush_band_styled_line(&mut line, &mut line_width, &mut rows);
                // `cut_to_columns`'s rule, on characters rather than a string:
                // a piece is pushed even when it does not fit a fresh row, so a
                // character wider than the room still lands (the 2-column floor
                // under an unrepresentable one; matching `cut_to_columns`, which
                // pushes the character regardless).
                for piece in cut_chars_to_columns(&chars, room) {
                    let piece_width = styled_width(&piece);
                    if line_width + piece_width > room && !line.is_empty() {
                        flush_band_styled_line(&mut line, &mut line_width, &mut rows);
                    }
                    line.extend_from_slice(&piece);
                    line_width += piece_width;
                }
                continue;
            }
            if line.is_empty() {
                line.extend_from_slice(&chars);
                line_width = word_width;
            } else if line_width + 1 + word_width <= room {
                line.push((' ', base));
                line.extend_from_slice(&chars);
                line_width += 1 + word_width;
            } else {
                flush_band_styled_line(&mut line, &mut line_width, &mut rows);
                line.extend_from_slice(&chars);
                line_width = word_width;
            }
        }
        flush_band_styled_line(&mut line, &mut line_width, &mut rows);
    }
    rows
}

/// [`flush_band_line`](tty.rs) over styled characters: push the row built so
/// far, if any. An empty row would only ever come from blank words, which the
/// tokeniser already drops, so an empty buffer means nothing to flush.
#[allow(dead_code)]
fn flush_band_styled_line(
    line: &mut Vec<StyledChar>,
    line_width: &mut usize,
    rows: &mut Vec<BandBody>,
) {
    if !line.is_empty() {
        rows.push(styled_spans(line));
        line.clear();
    }
    *line_width = 0;
}

/// [`cut_to_columns`](tty.rs) over styled characters: split a run into
/// consecutive pieces of at most `room` display columns.
#[allow(dead_code)]
fn cut_chars_to_columns(chars: &[StyledChar], room: usize) -> Vec<Vec<StyledChar>> {
    let mut pieces: Vec<Vec<StyledChar>> = Vec::new();
    let mut piece: Vec<StyledChar> = Vec::new();
    let mut width = 0usize;
    for (character, style) in chars {
        let ch_width = char_width(*character);
        if !piece.is_empty() && width + ch_width > room {
            pieces.push(std::mem::take(&mut piece));
            width = 0;
        }
        piece.push((*character, *style));
        width += ch_width;
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    pieces
}

/// Wrap already-lexed markdown rows into band rows, preserving every span's
/// style. This is the path `styled_text_rows` (`tty.rs:9857`) would take once
/// the band is ready to render styled answers.
///
/// `limiter` is a per-ROW width budget, mirroring the way the transcript's
/// `styled_markdown_rows` (`tty.rs:7252`) reserves room for its gutter and
/// block chrome: the first line a wrapped row lands on may have less body room
/// than its continuations. `None` means the whole `room` is available. The
/// limiter can only SHRINK a row's budget (it is clamped to `room`), so the
/// erase invariant still holds.
///
/// A row whose spans are empty (a paragraph gap) comes back as one empty row,
/// matching what [`styled_rows`] treats as a blank line. The one thing this
/// does NOT reproduce from `wrap_band_text` is the space-collapse and the
/// long-word placement: markdown's own wrap is `wrap_styled`, whose `trim:
/// false` rule keeps a separator and fills the current row's remainder.
#[allow(dead_code)]
pub(crate) fn band_styled_rows_from(
    rows: &[StyledRow],
    room: usize,
    limiter: Option<&dyn Fn(usize) -> usize>,
) -> Vec<BandBody> {
    let room = room.max(2);
    let mut out: Vec<BandBody> = Vec::new();
    for row in rows {
        if row.spans.is_empty() {
            out.push(Vec::new());
            continue;
        }
        // Same defence as [`band_styled_rows_with`]: an already-lexed row still
        // carries whatever characters the source had, and an escape sequence in
        // it would be measured as visible columns.
        let cleaned: Vec<Span<'static>> = strip_ansi_spans(&row.spans);
        let budget = limiter.map_or(room, |limit| limit(room)).clamp(2, room);
        out.extend(wrap_styled(&cleaned, budget));
    }
    out
}

/// Remove terminal control sequences from a styled run, keeping each surviving
/// character's style.
///
/// Only the sequences `Span::width` would otherwise mis-measure matter, but
/// stripping the whole escape family is simpler and matches
/// `tty::strip_ansi_sequences` (`tty.rs:8644`) in intent. `ESC` alone (a bare
/// 0x1B with no sequence) is dropped too: it draws nothing. This covers CSI,
/// OSC, DCS/SOS/PM/APC string controls (both 7-bit `ESC …` and 8-bit C1 forms),
/// and their `BEL`/`ST` terminators.
fn strip_ansi_chars(flat: Vec<StyledChar>) -> Vec<StyledChar> {
    let mut out: Vec<StyledChar> = Vec::with_capacity(flat.len());
    let mut index = 0usize;
    while index < flat.len() {
        let (character, style) = flat[index];
        match character {
            '\u{1b}' => {
                index += 1;
                match flat.get(index).map(|(c, _)| *c) {
                    // CSI: `ESC [ params… final` where final is 0x40..=0x7E.
                    Some('[') => {
                        index += 1;
                        skip_csi_chars(&flat, &mut index);
                    }
                    // OSC: `ESC ] … BEL` or `… ESC \`.
                    Some(']') => {
                        index += 1;
                        skip_string_control_chars(&flat, &mut index);
                    }
                    // DCS, SOS, PM and APC are string controls too.
                    Some('P' | 'X' | '^' | '_') => {
                        index += 1;
                        skip_string_control_chars(&flat, &mut index);
                    }
                    // Any other two-character escape: drop the introducer's partner.
                    Some('\n' | '\t') => {}
                    Some(_) => index += 1,
                    None => {}
                }
            }
            // 8-bit C1 controls with a 7-bit CSI/OSC/string-control equivalent.
            '\u{9b}' => {
                index += 1;
                skip_csi_chars(&flat, &mut index);
            }
            '\u{9d}' => {
                index += 1;
                skip_string_control_chars(&flat, &mut index);
            }
            '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => {
                index += 1;
                skip_string_control_chars(&flat, &mut index);
            }
            // Keep layout whitespace; drop every other C0/C1 control.
            '\n' | '\t' => {
                out.push((character, style));
                index += 1;
            }
            character if character.is_control() => index += 1,
            _ => {
                out.push((character, style));
                index += 1;
            }
        }
    }
    out
}

fn skip_csi_chars(flat: &[StyledChar], index: &mut usize) {
    while *index < flat.len() {
        let (character, _) = flat[*index];
        if ('\u{20}'..='\u{3f}').contains(&character) {
            *index += 1;
            continue;
        }
        if ('\u{40}'..='\u{7e}').contains(&character) {
            *index += 1;
            break;
        }
        break;
    }
}

fn skip_string_control_chars(flat: &[StyledChar], index: &mut usize) {
    while *index < flat.len() {
        let (character, _) = flat[*index];
        *index += 1;
        if character == '\u{7}' {
            break;
        }
        if character == '\u{1b}' && flat.get(*index).map(|(c, _)| *c) == Some('\\') {
            *index += 1;
            break;
        }
    }
}

/// [`strip_ansi_chars`] over spans, re-grouping runs that share a style.
fn strip_ansi_spans(spans: &[Span<'static>]) -> Vec<Span<'static>> {
    let cleaned = strip_ansi_chars(flatten_spans(spans));
    spans_from_flat(&cleaned, &[(0, cleaned.len())])
}

/// Sanitize model/tool text before it reaches the Markdown scanner.
///
/// The transcript's `display_text` already strips terminal sequences, but
/// `markdown::styled_rows`, direct table parsing and `file_code_line` are also
/// callable on raw tool output. Keeping this at the renderer boundary means an
/// escape cannot become a styled span, a table-width character, or a fence
/// delimiter merely because a caller skipped the UI pre-pass.
fn sanitize_markdown_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return std::borrow::Cow::Borrowed(text);
    }
    let flat: Vec<StyledChar> = text
        .chars()
        .map(|character| (character, Style::default()))
        .collect();
    let cleaned: String = strip_ansi_chars(flat)
        .into_iter()
        .map(|(character, _)| character)
        .collect();
    std::borrow::Cow::Owned(cleaned)
}

// ---------------------------------------------------------------------------
// Tables — the port of `src/components/MarkdownTable.tsx`
// ---------------------------------------------------------------------------

/// `SAFETY_MARGIN` (`src/components/MarkdownTable.tsx:15`): subtracted from the
/// terminal width once when sizing columns (`:128`) and again in the
/// post-layout check that falls back to the vertical format (`:315`).
const TABLE_SAFETY_MARGIN: usize = 4;

/// `MIN_COLUMN_WIDTH` (`MarkdownTable.tsx:18`).
const MIN_COLUMN_WIDTH: usize = 3;

/// `MAX_ROW_LINES` (`:25`): a table whose tallest wrapped row would exceed this
/// renders in the vertical key-value format instead of a grid (`:184`).
const TABLE_MAX_ROW_LINES: usize = 4;

/// Default table width for [`styled_rows`] when no viewport is available.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const TABLE_ASSUMED_TERMINAL_WIDTH: usize = 80;

/// `renderBorderLine` (`:227-231`): `(left, mid, cross, right)` per border kind.
const BORDER_TOP: (char, char, char, char) = ('\u{250c}', '\u{2500}', '\u{252c}', '\u{2510}');
const BORDER_MIDDLE: (char, char, char, char) = ('\u{251c}', '\u{2500}', '\u{253c}', '\u{2524}');
const BORDER_BOTTOM: (char, char, char, char) = ('\u{2514}', '\u{2500}', '\u{2534}', '\u{2518}');

/// The vertical cell border `renderRowLines` starts every row with (`:209`) and
/// closes every cell with (`:218`).
const CELL_BORDER: char = '\u{2502}';

/// The rule `renderVerticalFormat` separates data rows with (`:245`).
const VERTICAL_SEPARATOR: char = '\u{2500}';

/// One `mrow` of a table's `align` (`:217`, `token.align?.[colIndex] ?? 'left'`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableAlign {
    Left,
    Center,
    Right,
}

/// The facts of marked's `table` token that `MarkdownTable` reads: the header
/// cell sources, the per-column alignment, and the data rows — each already
/// padded or truncated to the header's cell count, which is what marked's
/// `splitCells(row, header.length)` does (`MarkdownTable.tsx:111` reads
/// `row[colIndex]?.tokens` and treats a missing cell as empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TableToken {
    pub header: Vec<String>,
    pub align: Vec<Option<TableAlign>>,
    pub rows: Vec<Vec<String>>,
}

/// marked's `splitCells` helper: every *unescaped* `|` becomes a two-character
/// ` |`, the line then splits on `" |"`, a blank first/last chunk is dropped,
/// and each remaining chunk is trimmed and `\|` unescaped. With `count` (a data
/// row) the result is truncated to, or padded with `""` up to, the header's
/// cell count.
fn split_cells(line: &str, count: Option<usize>) -> Vec<String> {
    let characters: Vec<char> = line.chars().collect();
    let mut text = String::with_capacity(line.len() + 8);
    for (index, character) in characters.iter().enumerate() {
        if *character == '|' {
            let backslashes = characters[..index]
                .iter()
                .rev()
                .take_while(|previous| **previous == '\\')
                .count();
            text.push_str(if backslashes % 2 == 1 { "|" } else { " |" });
        } else {
            text.push(*character);
        }
    }
    let mut cells: Vec<&str> = text.split(" |").collect();
    if cells.first().is_some_and(|cell| cell.trim().is_empty()) {
        cells.remove(0);
    }
    if cells.last().is_some_and(|cell| cell.trim().is_empty()) {
        cells.pop();
    }
    if let Some(count) = count {
        if cells.len() > count {
            cells.truncate(count);
        }
        while cells.len() < count {
            cells.push("");
        }
    }
    cells
        .into_iter()
        .map(|cell| cell.trim().replace("\\|", "|"))
        .collect()
}

/// One delimiter cell. A valid cell is a run of dashes with an optional colon on
/// either end — `-+`, `:-+`, `-+:`, `:-+:` — which is exactly the union of the
/// three tests marked runs (`^ *-+: *$`, `^ *:-+: *$`, `^ *:-+ *$`, in that
/// order). Returns the alignment the cell asks for, `None` for a plain dash
/// run, and `None` as an outer `Option` when the cell is not a delimiter cell at
/// all — the whole table is then refused, which is why `:` and `-:-` are not
/// tables (probe `.tmp-a1-probe/delim-gate2.ts`: `a\n:\nb` and `a\n-:-\nb` are
/// both paragraphs).
fn delimiter_cell(cell: &str) -> Option<Option<TableAlign>> {
    let trimmed = cell.trim();
    let body = trimmed.strip_suffix(':').unwrap_or(trimmed);
    let leading = body.starts_with(':');
    let dashes = if leading { &body[1..] } else { body };
    if dashes.is_empty() || !dashes.chars().all(|character| character == '-') {
        return None;
    }
    Some(match (leading, trimmed.ends_with(':')) {
        (true, true) => Some(TableAlign::Center),
        (false, true) => Some(TableAlign::Right),
        (true, false) => Some(TableAlign::Left),
        (false, false) => None,
    })
}

/// marked's delimiter-row parse, as far as a table token's `align` depends on
/// it. The delimiter line may hold only `-`, `:`, `|` and spaces, it must
/// mention a `|` or a `:` — a dash-only underline is an lheading or a paragraph,
/// never a table, even at four columns of indent (probes 1 and 2:
/// `a\n---\nb`, `   a\n   ---\n   b`, `a\n    ---\nb` and `| a |\n---\n| 1 |`
/// hold no table token) — and every cell must be a [`delimiter_cell`]. The
/// cell list comes from the same `splitCells` the header uses, and its length
/// is the column count the header must match (`if (headers.length !==
/// aligns.length) return`).
fn parse_delimiter(line: &str) -> Option<Vec<Option<TableAlign>>> {
    if line
        .chars()
        .take_while(|character| character.is_whitespace())
        .any(|character| character != ' ')
    {
        // ` *` matches spaces only; a tab can never be consumed.
        return None;
    }
    let rest = line.trim_start_matches(' ');
    let rest = rest.strip_prefix('|').unwrap_or(rest);
    if rest.is_empty()
        || !rest
            .chars()
            .all(|character| matches!(character, '-' | ':' | '|' | ' '))
        || !rest.contains(['|', ':'])
    {
        return None;
    }
    let cells = split_cells(line, None);
    if cells.is_empty() {
        return None;
    }
    cells.iter().map(|cell| delimiter_cell(cell)).collect()
}

/// marked's body-row stoppers: a blank line, an hr, an ATX heading, a
/// blockquote, an indented/tab-indented code line, a fence, a list bullet, or
/// an HTML tag. Every one of these starts its own token instead of extending
/// the table (`MarkdownTable.tsx` never sees them as rows).
fn table_body_stopper(line: &str) -> bool {
    let trimmed = line.trim_start();
    if line.trim().is_empty() {
        return true;
    }
    if is_hr(line) || atx_heading(line).is_some() || fence_marker(line).is_some() {
        return true;
    }
    if trimmed.starts_with('>') || trimmed.starts_with('<') {
        return true;
    }
    // `code`: four columns of indent, or a tab anywhere in the leading run.
    let indent = line.len() - trimmed.len();
    if indent >= 4
        || line
            .chars()
            .take_while(|character| character.is_whitespace())
            .any(|character| character != ' ')
    {
        return true;
    }
    list_item(line).is_some()
}

/// marked's `table` block token, recognised at a block boundary. The header
/// line must be non-blank with fewer than four columns of indent and no leading
/// tab (the `code` and `list` tokenizers are tried first, which the caller's
/// branch order already models), and the following line must be a delimiter row
/// with the same cell count. Returns the token and the index of the first line
/// after it; the blank lines marked folds into the token's `raw` are left for
/// the caller, whose gap handling emits one blank row either way.
pub(crate) fn parse_table(lines: &[&str], start: usize) -> Option<(TableToken, usize)> {
    let header_line = *lines.get(start)?;
    let trimmed = header_line.trim_start();
    let indent = header_line.len() - trimmed.len();
    if trimmed.is_empty()
        || indent >= 4
        || header_line
            .chars()
            .take_while(|character| character.is_whitespace())
            .any(|character| character != ' ')
        || html_block_start(header_line).is_some()
    {
        return None;
    }
    let align = parse_delimiter(*lines.get(start + 1)?)?;
    let header = split_cells(header_line, None);
    if header.len() != align.len() {
        return None;
    }
    let columns = header.len();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut index = start + 2;
    while index < lines.len() {
        if table_body_stopper(lines[index]) {
            break;
        }
        rows.push(split_cells(lines[index], Some(columns)));
        index += 1;
    }
    Some((
        TableToken {
            header,
            align,
            rows,
        },
        index,
    ))
}

/// Flat styled scalars used by the band's character and ANSI helpers.
type StyledChar = (char, Style);

fn flatten_spans(spans: &[Span<'static>]) -> Vec<StyledChar> {
    spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .chars()
                .map(move |character| (character, style))
        })
        .collect()
}

fn styled_spans(flat: &[StyledChar]) -> Vec<Span<'static>> {
    spans_from_flat(flat, &[(0, flat.len())])
}

/// The band's legacy scalar-by-scalar width; table geometry uses `TableCell`.
fn styled_width(flat: &[StyledChar]) -> usize {
    flat.iter()
        .map(|(character, _)| char_width(*character))
        .sum()
}

fn char_width(character: char) -> usize {
    ratatui::text::Text::from(character.to_string()).width()
}

fn display_width(text: &str) -> usize {
    ratatui::text::Text::from(text.to_string()).width()
}

/// The plain (escape-free) text of a styled run — this port carries no escape
/// bytes, so the concatenated span contents ARE the string `stripAnsi` hands
/// `getMinWidth`/`getIdealWidth`/`padAligned`'s width argument.
fn plain_text(spans: &[Span<'static>]) -> String {
    spans.iter().map(|span| span.content.as_ref()).collect()
}

/// `padAligned` (`src/utils/markdown.ts:366-381`): the center case rounds its
/// left pad DOWN (`Math.floor`), so an odd remainder leaves the extra column on
/// the right; a null alignment pads right.
fn pad_left(padding: usize, align: Option<TableAlign>) -> usize {
    match align {
        Some(TableAlign::Center) => padding / 2,
        Some(TableAlign::Right) => padding,
        _ => 0,
    }
}

/// `expandTabs` (`node_modules/wrap-ansi/index.js:321-342`): each tab becomes
/// `TAB_SIZE - (visible % TAB_SIZE)` spaces, measured from the line start.
const TAB_SIZE: usize = 8;

/// `MarkdownTable`'s column sizing (`:108-156`) plus the hard-wrap flag: the
/// ideal widths when they fit, else each column keeps its longest-word minimum
/// and the remaining room is shared out by overflow share, else every column is
/// scaled down proportionally and words may break. The two divisions are
/// floating point in legacy (`:147`, `:154`), so they are floating point here:
/// integer arithmetic rounds differently whenever the product lands a hair
/// under an integer, which would move a column by a whole character.
fn column_widths(
    min: &[usize],
    ideal: &[usize],
    columns: usize,
    terminal_width: usize,
) -> (Vec<usize>, bool) {
    let border_overhead = 1 + columns * 3;
    let available = terminal_width
        .saturating_sub(border_overhead)
        .saturating_sub(TABLE_SAFETY_MARGIN)
        .max(columns * MIN_COLUMN_WIDTH);
    let total_min: usize = min.iter().sum();
    let total_ideal: usize = ideal.iter().sum();
    if total_ideal <= available {
        return (ideal.to_vec(), false);
    }
    if total_min <= available {
        let extra_space = available - total_min;
        let overflows: Vec<usize> = ideal
            .iter()
            .zip(min)
            .map(|(ideal, min)| ideal - min)
            .collect();
        let total_overflow: usize = overflows.iter().sum();
        let widths = min
            .iter()
            .zip(overflows.iter())
            .map(|(min, overflow)| {
                if total_overflow == 0 {
                    *min
                } else {
                    min + ((*overflow as f64 / total_overflow as f64) * extra_space as f64).floor()
                        as usize
                }
            })
            .collect();
        return (widths, false);
    }
    let scale = available as f64 / total_min as f64;
    let widths = min
        .iter()
        .map(|min| ((*min as f64 * scale).floor() as usize).max(MIN_COLUMN_WIDTH))
        .collect();
    (widths, true)
}

/// `renderBorderLine` (`:226-238`).
fn render_border_line(widths: &[usize], kind: (char, char, char, char)) -> String {
    let (left, mid, cross, right) = kind;
    let mut line = String::new();
    line.push(left);
    for (index, width) in widths.iter().enumerate() {
        for _ in 0..width + 2 {
            line.push(mid);
        }
        line.push(if index + 1 < widths.len() {
            cross
        } else {
            right
        });
    }
    line
}

/// `renderRowLines` (`:188-223`): wrap every cell to its column, stack the row
/// to its tallest cell with each shorter cell centred vertically
/// (`Math.floor((maxLines - lines) / 2)`, `:204`), and lay each line out as
/// `│ <padded> │<padded> │`. Headers are always centred (`:217`); data follows
/// the column's alignment, defaulting to left.
fn render_row_lines(
    wrapped: Vec<Vec<CellLine>>,
    widths: &[usize],
    align: &[Option<TableAlign>],
    is_header: bool,
) -> Vec<Vec<Span<'static>>> {
    let tallest = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let mut cells: Vec<_> = wrapped
        .into_iter()
        .map(|lines| ((tallest - lines.len()) / 2, lines.into_iter()))
        .collect();
    let mut result: Vec<Vec<Span<'static>>> = Vec::new();
    for line_index in 0..tallest {
        let mut line: Vec<Span<'static>> = vec![Span::raw(CELL_BORDER.to_string())];
        for (column, (offset, lines)) in cells.iter_mut().enumerate() {
            let content = if line_index >= *offset {
                lines.next().unwrap_or_default()
            } else {
                CellLine::default()
            };
            let width = widths[column];
            let alignment = if is_header {
                Some(TableAlign::Center)
            } else {
                align.get(column).copied().flatten()
            };
            let padding = width.saturating_sub(content.width);
            let left = pad_left(padding, alignment);
            line.push(Span::raw(" "));
            if left > 0 {
                line.push(Span::raw(" ".repeat(left)));
            }
            line.extend(content.spans.into_iter().map(|mut span| {
                if is_header {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                }
                span
            }));
            if padding > left {
                line.push(Span::raw(" ".repeat(padding - left)));
            }
            line.push(Span::raw(format!(" {CELL_BORDER}")));
        }
        result.push(line);
    }
    result
}

/// `renderVerticalFormat` (`:241-288`): each data row becomes one
/// `label: value` run per cell, rows separated by a `min(terminal - 1, 40)`
/// rule, and a value that overflows its first line re-wraps to the wider
/// continuation width behind a two-space indent.
fn render_vertical_format(
    header: &[TableCell],
    cells: &[Vec<TableCell>],
    terminal_width: usize,
) -> Vec<Vec<Span<'static>>> {
    let separator_width = terminal_width.saturating_sub(1).min(40);
    let separator: String = std::iter::repeat_n(VERTICAL_SEPARATOR, separator_width).collect();
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    for (row_index, row) in cells.iter().enumerate() {
        if row_index > 0 {
            lines.push(vec![Span::raw(separator.clone())]);
        }
        for (column, cell) in row.iter().enumerate() {
            let label = if header[column].text.is_empty() {
                format!("Column {}", column + 1)
            } else {
                header[column].text.clone()
            };
            let first_line_width = terminal_width.saturating_sub(Span::raw(&label).width() + 3);
            let subsequent_width = terminal_width.saturating_sub(3);
            let value = cell.collapsed();
            let mut first_pass = value.wrap(first_line_width.max(10), false).into_iter();
            let mut line = vec![
                Span::styled(
                    format!("{label}:"),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ];
            line.extend(first_pass.next().unwrap().spans);
            lines.push(line);
            if !first_pass.as_slice().is_empty() && subsequent_width > first_line_width {
                let joined = TableCell::rejoin_trimmed(first_pass.as_slice());
                first_pass = joined.wrap(subsequent_width, false).into_iter();
            }
            for continuation in first_pass {
                if continuation
                    .spans
                    .iter()
                    .all(|span| span.content.trim().is_empty())
                {
                    continue;
                }
                let mut line = vec![Span::raw("  ")];
                line.extend(continuation.spans);
                lines.push(line);
            }
        }
    }
    lines
}

/// `MarkdownTable`'s whole decision (`:106-320`) for one table token at one
/// terminal width: the grid lines, or the vertical key-value lines when a row
/// would wrap past `MAX_ROW_LINES` (`:184`) or the finished grid still reaches
/// within `SAFETY_MARGIN` of the edge (`:315`).
pub(crate) fn table_lines(token: &TableToken, terminal_width: usize) -> Vec<Vec<Span<'static>>> {
    let columns = token.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let cells: Vec<Vec<TableCell>> = std::iter::once(&token.header)
        .chain(&token.rows)
        .map(|row| {
            (0..columns)
                .map(|col| TableCell::new(&style_inline(row.get(col).map_or("", String::as_str))))
                .collect()
        })
        .collect();
    let mut min = vec![MIN_COLUMN_WIDTH; columns];
    let mut ideal = vec![MIN_COLUMN_WIDTH; columns];
    for row in &cells {
        for (column, cell) in row.iter().enumerate() {
            min[column] = min[column].max(cell.min);
            ideal[column] = ideal[column].max(cell.ideal);
        }
    }
    let (widths, hard) = column_widths(&min, &ideal, columns, terminal_width);
    let vertical = || render_vertical_format(&cells[0], &cells[1..], terminal_width);
    let mut lines = vec![vec![Span::raw(render_border_line(&widths, BORDER_TOP))]];
    for (index, row) in cells.iter().enumerate() {
        let wrapped: Vec<_> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &w)| cell.wrap(w, hard))
            .collect();
        if wrapped
            .iter()
            .any(|lines| lines.len() > TABLE_MAX_ROW_LINES)
        {
            return vertical();
        }
        lines.extend(render_row_lines(wrapped, &widths, &token.align, index == 0));
        if index == 0 || index + 1 < cells.len() {
            lines.push(vec![Span::raw(render_border_line(&widths, BORDER_MIDDLE))]);
        }
    }
    lines.push(vec![Span::raw(render_border_line(&widths, BORDER_BOTTOM))]);
    let budget = terminal_width.saturating_sub(TABLE_SAFETY_MARGIN);
    if lines
        .iter()
        .any(|line| line.iter().map(Span::width).sum::<usize>() > budget)
    {
        return vertical();
    }
    lines
}

/// The grid rows for one table token, as transcript rows. `Block::Plain` because
/// `tty.rs`'s match over `Block` is exhaustive and a table row carries no chrome
/// of its own — the borders are the row's own text.
fn table_rows(token: &TableToken, terminal_width: usize) -> Vec<StyledRow> {
    table_lines(token, terminal_width)
        .into_iter()
        .map(|spans| StyledRow {
            block: Block::Plain,
            spans,
        })
        .collect()
}

fn is_blank_row(row: &StyledRow) -> bool {
    row.spans.is_empty() && row.block == Block::Plain
}

/// `formatToken`'s own `table` branch (`markdown.ts:203-257`) — NOT the
/// `<MarkdownTable>` grid that [`table_lines`] ports. Which of the two a table
/// token gets is decided one level up: `Markdown.tsx:143-151` routes only
/// TOP-LEVEL `table` tokens to `<MarkdownTable>`, so a token that `marked`
/// nested inside another block (a blockquote's, a list item's) falls through to
/// this branch instead. Column width is the plain-text maximum over header and
/// every cell, floored at 3; there is no wrapping, no border drawing and no
/// vertical fallback, because this branch never looks at the terminal width.
/// Legacy truth: `tests/golden/markdown_table_oracle2.json` key
/// `md:quote_then_table`, whose rows are `| a   |` / `|-----|` / `| 1   |` behind
/// the quote bar, plus the two-column and alignment shapes pinned by the test
/// `nested_table_columns_use_the_format_token_padding_rule`.
fn format_token_table_lines(token: &TableToken) -> Vec<Vec<Span<'static>>> {
    let columns = token.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let header_cells: Vec<Vec<Span<'static>>> =
        token.header.iter().map(|cell| style_inline(cell)).collect();
    let data_cells: Vec<Vec<Vec<Span<'static>>>> = token
        .rows
        .iter()
        .map(|row| {
            (0..columns)
                .map(|column| {
                    row.get(column)
                        .map_or_else(Vec::new, |cell| style_inline(cell))
                })
                .collect()
        })
        .collect();
    // `columnWidths` (`markdown.ts:206-215`): `stringWidth` of the DISPLAY text
    // (escapes stripped) of each cell, column-max, then `Math.max(…, 3)`.
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            let mut max = display_width(&plain_text(&header_cells[column]));
            for row in &data_cells {
                max = max.max(display_width(&plain_text(&row[column])));
            }
            max.max(3)
        })
        .collect();
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    // Header and each data row: legacy builds `'| '`, then per column
    // `padAligned(cell, width, align) + ' | '`, and `trimEnd()`s the row
    // (`markdown.ts:217-232`, `:244-256`). That `' | '` joiner is what puts
    // exactly one space on each side of every cell — so an interior pipe carries
    // a space before AND after it, and the closing pipe keeps its leading space
    // while losing the trailing one to the trim.
    let row_line = |cells: &[Vec<Span<'static>>]| -> Vec<Span<'static>> {
        let mut line: Vec<Span<'static>> = vec![Span::raw("| ".to_owned())];
        let last = cells.len() - 1;
        for (column, cell) in cells.iter().enumerate() {
            let width = widths[column];
            let padding = width.saturating_sub(display_width(&plain_text(cell)));
            let left = pad_left(padding, token.align.get(column).copied().flatten());
            if left > 0 {
                line.push(Span::raw(" ".repeat(left)));
            }
            line.extend(cell.iter().cloned());
            let right = padding - left;
            if right > 0 {
                line.push(Span::raw(" ".repeat(right)));
            }
            line.push(Span::raw(if column == last {
                " |".to_owned()
            } else {
                " | ".to_owned()
            }));
        }
        line
    };
    lines.push(row_line(&header_cells));
    // Separator: `'|'` then `'-'.repeat(width + 2)` and a `'|'` per column
    // (`:234-242`) — the `+2` is the cell's two spaces, and alignment colons are
    // never shown.
    let mut separator = String::from("|");
    for width in &widths {
        separator.push_str(&"-".repeat(width + 2));
        separator.push('|');
    }
    lines.push(vec![Span::raw(separator)]);
    for row in &data_cells {
        lines.push(row_line(row));
    }
    lines
}




































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
