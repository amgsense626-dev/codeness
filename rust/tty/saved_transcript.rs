use std::collections::VecDeque;

use super::{MAX_TRANSCRIPT_ENTRIES, TranscriptEntry, TranscriptKind};
use crate::{
    api::{ContentBlock, RichMessage},
    session::Session,
};

fn tag_field<'a>(text: &'a str, open: &str, close: &str) -> Option<(&'a str, &'a str)> {
    text.strip_prefix(open)?.split_once(close)
}

fn command_record(mut text: &str) -> Option<String> {
    let (mut name, mut label, mut args) = (None, None, None);
    while !text.is_empty() {
        let tail = if let Some((value, tail)) = tag_field(text, "<command-name>", "</command-name>")
        {
            if name.replace(value).is_some() {
                return None;
            }
            tail
        } else if let Some((value, tail)) =
            tag_field(text, "<command-message>", "</command-message>")
        {
            if label.replace(value).is_some() {
                return None;
            }
            tail
        } else if let Some((value, tail)) = tag_field(text, "<command-args>", "</command-args>") {
            if args.replace(value).is_some() {
                return None;
            }
            tail
        } else {
            return None;
        };
        text = tail.trim_start();
    }
    let name = name?.trim().trim_start_matches('/');
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>'))
    {
        return None;
    }
    let args = args.unwrap_or_default().trim();
    Some(if args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    })
}

pub(super) fn saved_user_entry(raw: &str) -> Option<TranscriptEntry> {
    let text = raw.trim();
    if text.is_empty()
        || text.starts_with("<local-command-caveat>")
        || text.starts_with("<system-reminder>")
    {
        return None;
    }
    if (text.starts_with("<command-name>") || text.starts_with("<command-message>"))
        && let Some(command) = command_record(text)
    {
        return Some(TranscriptEntry::user(command));
    }
    if let Some(command) = text
        .strip_prefix("<bash-input>")
        .and_then(|body| body.strip_suffix("</bash-input>"))
    {
        return Some(TranscriptEntry::user(format!("!{}", command.trim())));
    }
    if let Some((stdout, tail)) = tag_field(text, "<bash-stdout>", "</bash-stdout>")
        && let Some(stderr) = tail
            .trim()
            .strip_prefix("<bash-stderr>")
            .and_then(|body| body.strip_suffix("</bash-stderr>"))
    {
        let separator = if stdout.is_empty() || stdout.ends_with('\n') || stderr.is_empty() {
            ""
        } else {
            "\n"
        };
        return Some(TranscriptEntry::tool_result(format!(
            "{stdout}{separator}{stderr}"
        )));
    }
    for (open, close) in [
        ("<local-command-stdout>", "</local-command-stdout>"),
        ("<local-command-stderr>", "</local-command-stderr>"),
        ("<bash-stdout>", "</bash-stdout>"),
        ("<bash-stderr>", "</bash-stderr>"),
    ] {
        if let Some(output) = text
            .strip_prefix(open)
            .and_then(|body| body.strip_suffix(close))
        {
            return Some(TranscriptEntry::tool_result(output));
        }
    }
    Some(TranscriptEntry::user(raw))
}

fn prompt_entry(message: &RichMessage, canonical: Option<&str>) -> Option<TranscriptEntry> {
    let text = canonical.or_else(|| {
        message.content.iter().find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
    });
    text.and_then(saved_user_entry)
}

pub(super) fn entries(session: &Session) -> Vec<TranscriptEntry> {
    let mut entries = VecDeque::new();
    visit(session, true, |entry| {
        if entry.kind == TranscriptKind::ToolUse || !entry.text.trim().is_empty() {
            if entries.len() == MAX_TRANSCRIPT_ENTRIES {
                entries.pop_front();
            }
            entries.push_back(entry);
        }
    });
    Vec::from(entries)
}

pub(super) fn visit(
    session: &Session,
    show_tool_activity: bool,
    mut append: impl FnMut(TranscriptEntry),
) {
    if session.rich_history.is_empty() {
        for message in &session.messages {
            match message.role.as_str() {
                "user" => saved_user_entry(&message.content)
                    .into_iter()
                    .for_each(&mut append),
                "assistant" => append(TranscriptEntry::assistant(&message.content)),
                _ => {}
            }
        }
    } else {
        let prompts = session.aligned_display_prompts();
        for (index, message) in session.rich_history.iter().enumerate() {
            match message.role.as_str() {
                "assistant" => {
                    let mut text = String::new();
                    for block in &message.content {
                        match block {
                            ContentBlock::Text(part) => text.push_str(part),
                            ContentBlock::ResponsesReasoning(item) if show_tool_activity => {
                                append(TranscriptEntry::thinking(item.summary_text()));
                            }
                            ContentBlock::Reasoning(body)
                            | ContentBlock::Thinking { thinking: body, .. }
                                if show_tool_activity =>
                            {
                                append(TranscriptEntry::thinking(body));
                            }
                            ContentBlock::ToolUse(call) => {
                                append(TranscriptEntry::assistant(std::mem::take(&mut text)));
                                if show_tool_activity {
                                    append(
                                        TranscriptEntry::tool_call(&call.name, &call.input)
                                            .with_id(&call.id),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    append(TranscriptEntry::assistant(text));
                }
                "user" => {
                    let mut has_result = false;
                    for block in &message.content {
                        match block {
                            ContentBlock::ToolResult(result) => {
                                has_result = true;
                                if show_tool_activity {
                                    append(
                                        TranscriptEntry::tool_result_for(
                                            &result.content,
                                            result.is_error,
                                        )
                                        .with_id(&result.id),
                                    );
                                }
                            }
                            ContentBlock::ToolReferences { .. } => has_result = true,
                            _ => {}
                        }
                    }
                    if !has_result
                        && message.is_meta != Some(true)
                        && let Some(entry) = prompt_entry(message, prompts.get(&index).copied())
                    {
                        append(entry);
                    }
                }
                _ => {}
            }
        }
    }
}
















































































































































































 
