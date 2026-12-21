use super::{
    TranscriptEntry, TranscriptKind, display_multiline_text, saved_transcript::saved_user_entry,
};
use crate::session_jsonl::{self, EntryKind};

pub(super) const MAX_PREVIEW_MESSAGES: usize = 256;
pub(super) const MAX_PREVIEW_LINES: usize = 512;
pub(super) const MAX_PREVIEW_BYTES: usize = 512 * 1024;
pub(super) const MAX_PREVIEW_LINE_CHARS: usize = 4096;
pub(super) const PREVIEW_TRUNCATED_NOTE: &str =
    "  … preview truncated (showing the first messages)";
pub(super) const NATIVE_PREVIEW_MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct PreviewBody {
    pub(super) lines: Vec<String>,
    pub(super) messages: usize,
    pub(super) truncated: bool,
    bytes: usize,
}

impl PreviewBody {
    pub(super) fn push(&mut self, entry: &TranscriptEntry) {
        if self.truncated {
            return;
        }
        match entry.kind {
            TranscriptKind::User | TranscriptKind::Assistant => {
                self.push_text(entry.kind, &entry.text)
            }
            TranscriptKind::ToolResult if entry.id.is_none() => {
                self.push_text(entry.kind, &entry.text)
            }
            _ => {}
        }
    }

    pub(super) fn push_live(&mut self, entry: &TranscriptEntry) {
        if self.truncated {
            return;
        }
        if entry.kind == TranscriptKind::User {
            self.push_body("user", &entry.text);
        } else {
            self.push(entry);
        }
    }

    fn push_text(&mut self, kind: TranscriptKind, raw: &str) {
        if self.truncated {
            return;
        }
        if self.messages >= MAX_PREVIEW_MESSAGES {
            self.truncated = true;
            return;
        }
        let text = sanitized_preview_text(raw);
        if text.trim().is_empty() {
            return;
        }
        let mut added = false;
        if kind == TranscriptKind::ToolResult {
            for (i, line) in text.trim_end_matches('\n').split('\n').enumerate() {
                let marker = if i == 0 { kind.marker() } else { "     " };
                added |= self.push_line(format!("{marker}{line}"));
                if self.truncated {
                    break;
                }
            }
        } else {
            added = self.push_line(format!(
                "{}{}",
                preview_marker(kind),
                text.trim().replace('\n', " ")
            ));
        }
        if added {
            self.messages += 1;
        }
    }

    pub(super) fn push_body(&mut self, role: &str, body: &str) {
        if self.truncated {
            return;
        }
        match role {
            "assistant" => self.push_text(TranscriptKind::Assistant, body),
            "user" => {
                if let Some(entry) = saved_user_entry(body) {
                    self.push(&entry);
                }
            }
            _ => {}
        }
    }

    pub(super) fn push_legacy(&mut self, entry: &session_jsonl::TranscriptEntry) {
        if self.truncated || entry.is_meta || entry.is_compact_summary {
            return;
        }
        match entry.kind {
            EntryKind::Assistant => {
                self.push_text(TranscriptKind::Assistant, &entry.text_content())
            }
            EntryKind::User if !entry.has_tool_result() => {
                self.push_body("user", &legacy_prompt_text(entry));
            }
            _ => {}
        }
    }

    fn push_line(&mut self, mut line: String) -> bool {
        if line.chars().count() > MAX_PREVIEW_LINE_CHARS {
            line = truncate_chars(&line, MAX_PREVIEW_LINE_CHARS);
            self.truncated = true;
        }
        if self.lines.len() >= MAX_PREVIEW_LINES
            || self.bytes.saturating_add(line.len()) > MAX_PREVIEW_BYTES
        {
            self.truncated = true;
            return false;
        }
        self.bytes = self.bytes.saturating_add(line.len());
        self.lines.push(line);
        true
    }

    pub(super) fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

fn preview_marker(kind: TranscriptKind) -> &'static str {
    match kind {
        TranscriptKind::User => super::ui::design::USER_MARKER,
        TranscriptKind::Assistant => super::ui::design::ASSISTANT_MARKER,
        _ => kind.marker(),
    }
}

pub(super) fn legacy_preview(path: &std::path::Path) -> Option<PreviewBody> {
    let transcript =
        session_jsonl::read_transcript_preview(path, session_jsonl::TRANSCRIPT_PREVIEW_READ_BYTES)
            .ok()?;
    let mut preview = PreviewBody::default();
    for index in transcript.main_conversation_chain() {
        preview.push_legacy(&transcript.entries[index]);
        if preview.truncated {
            break;
        }
    }
    if transcript.stats.truncated {
        preview.mark_truncated();
    }
    Some(preview)
}

fn sanitized_preview_text(raw: &str) -> String {
    let cleaned = display_multiline_text(raw);
    let mut safe = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        match ch {
            '\u{2028}' | '\u{2029}' => safe.push('\n'),
            '\n' | '\t' => safe.push(ch),
            ch if !ch.is_control() => safe.push(ch),
            _ => {}
        }
    }
    safe
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}'
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut cut = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(at, _)| at);
    if cut == text.len() {
        return text.to_owned();
    }
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

fn legacy_prompt_text(entry: &session_jsonl::TranscriptEntry) -> String {
    let parts = entry
        .blocks
        .iter()
        .filter_map(session_jsonl::TranscriptBlock::as_text)
        .collect();
    session_jsonl::visible_prompt_blocks(parts).concat()
}

#[cfg(test)]
mod tests {
    use super::{MAX_PREVIEW_LINE_CHARS, MAX_PREVIEW_MESSAGES, PreviewBody};
    use crate::tty::TranscriptEntry;

    #[test]
    fn preview_uses_current_user_and_assistant_markers_for_cjk_text() {
        let mut preview = PreviewBody::default();
        preview.push(&TranscriptEntry::user("你好，世界"));
        preview.push(&TranscriptEntry::assistant("回答你好"));

        assert_eq!(preview.lines, vec!["❯ 你好，世界", "✦ 回答你好"]);
        assert!(preview.lines.iter().all(|line| !line.contains("You")));
        assert!(preview.lines.iter().all(|line| !line.contains("CodeNess")));
    }

    #[test]
    fn live_user_preview_uses_the_same_marker() {
        let mut preview = PreviewBody::default();
        preview.push_live(&TranscriptEntry::user("你好"));

        assert_eq!(preview.lines, vec!["❯ 你好"]);
    }

    #[test]
    fn tool_result_marker_and_continuation_layout_are_unchanged() {
        let mut preview = PreviewBody::default();
        preview.push(&TranscriptEntry::tool_result(format!(
            "first{}第二",
            char::from(10)
        )));

        assert_eq!(preview.lines, vec!["  ⎿  first", "     第二"]);
    }

    #[test]
    fn preview_keeps_history_and_cjk_truncation_limits() {
        let mut history = PreviewBody::default();
        for index in 0..MAX_PREVIEW_MESSAGES {
            history.push(&TranscriptEntry::assistant(format!("历史 {index}")));
        }
        assert_eq!(history.messages, MAX_PREVIEW_MESSAGES);
        history.push(&TranscriptEntry::assistant("不应加入"));
        assert!(history.truncated);
        assert_eq!(history.lines.len(), MAX_PREVIEW_MESSAGES);

        let mut long_line = PreviewBody::default();
        long_line.push(&TranscriptEntry::user("界".repeat(MAX_PREVIEW_LINE_CHARS)));
        assert!(long_line.truncated);
        assert_eq!(
            long_line.lines[0].chars().count(),
            MAX_PREVIEW_LINE_CHARS + 1
        );
        assert!(long_line.lines[0].ends_with('…'));
    }
}
