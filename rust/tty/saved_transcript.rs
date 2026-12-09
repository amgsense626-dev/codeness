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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Message;
    use crate::tools::{ToolCall, ToolResult};

    fn rich(role: &str, content: Vec<ContentBlock>) -> RichMessage {
        RichMessage {
            role: role.into(),
            content,
            is_meta: None,
        }
    }

    fn text(s: &str) -> ContentBlock {
        ContentBlock::Text(s.into())
    }

    fn prompts(session: &Session) -> Vec<String> {
        entries(session)
            .into_iter()
            .filter(|e| e.kind == TranscriptKind::User)
            .map(|e| e.text)
            .collect()
    }

    #[test]
    fn duplicated_openings_are_aligned_by_turn_and_only_saved_prompt_bytes_are_displayed() {
        let head = "repeat";
        let tail = "  界\n    <sample>literal</sample>  \n";
        let first = format!("{head}{tail}");
        let session = Session {
            messages: vec![
                Message::user(&first),
                Message::assistant("one".into()),
                Message::user(head),
                Message::assistant("two".into()),
            ],
            rich_history: vec![
                rich(
                    "user",
                    vec![
                        text(head),
                        ContentBlock::Image("payload one".into()),
                        text(tail),
                    ],
                ),
                rich(
                    "assistant",
                    vec![ContentBlock::ToolUse(ToolCall {
                        id: "r1".into(),
                        name: "Read".into(),
                        input: serde_json::json!({"file_path":"a.txt"}),
                    })],
                ),
                rich(
                    "user",
                    vec![ContentBlock::ToolResult(ToolResult::success(
                        "r1",
                        "read result",
                    ))],
                ),
                RichMessage::meta_user("background only"),
                rich("assistant", vec![text("one")]),
                rich(
                    "user",
                    vec![
                        text(head),
                        text(tail),
                        ContentBlock::InstructionAttachment {
                            path: "note".into(),
                            content: "hidden instructions".into(),
                        },
                    ],
                ),
                rich("assistant", vec![text("two")]),
            ],
            ..Session::default()
        };
        let original = serde_json::to_value(&session).unwrap();
        assert_eq!(
            session.aligned_display_prompts(),
            [(0, first.as_str()), (5, head)].into_iter().collect()
        );
        assert_eq!(prompts(&session), [first.as_str(), head]);
        let restored = entries(&session);
        assert_eq!(
            restored.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [
                TranscriptKind::User,
                TranscriptKind::ToolUse,
                TranscriptKind::ToolResult,
                TranscriptKind::Assistant,
                TranscriptKind::User,
                TranscriptKind::Assistant,
            ]
        );
        assert_eq!(restored[1].id.as_deref(), Some("r1"));
        assert_eq!(restored[2].text, "read result");
        assert_eq!(serde_json::to_value(session).unwrap(), original);
    }

    #[test]
    fn unmatched_or_missing_text_track_never_promotes_siblings_to_user_input() {
        let mut session = Session {
            rich_history: vec![
                rich("user", vec![text("known"), text("private context")]),
                rich("assistant", vec![text("saved answer")]),
            ],
            ..Session::default()
        };
        assert_eq!(prompts(&session), ["known"]);
        session.messages = vec![
            Message::user("knownprivate context"),
            Message::assistant("other answer".into()),
        ];
        assert!(session.aligned_display_prompts().is_empty());
        assert_eq!(prompts(&session), ["known"]);
        session.rich_history.clear();
        assert_eq!(prompts(&session), ["knownprivate context"]);
    }

    #[test]
    fn command_rows_and_tool_replies_keep_their_roles_and_do_not_turn_into_prompts() {
        let mut meta = rich("user", vec![text("meta A"), text("meta B")]);
        meta.is_meta = Some(true);
        let session = Session {
            rich_history: vec![
                RichMessage::user(
                    "<command-name>/example</command-name><command-args>--brief</command-args>",
                ),
                RichMessage::user("<local-command-stdout>local output</local-command-stdout>"),
                RichMessage::user("<local-command-caveat>invisible</local-command-caveat>"),
                RichMessage::user("<system-reminder>invisible</system-reminder>"),
                meta,
                rich(
                    "user",
                    vec![
                        ContentBlock::ToolResult(ToolResult::success("r", "result")),
                        text("not a question"),
                    ],
                ),
                rich(
                    "user",
                    vec![
                        ContentBlock::ToolReferences {
                            id: "t".into(),
                            names: vec!["hidden tool".into()],
                        },
                        text("internal"),
                    ],
                ),
                rich(
                    "user",
                    vec![ContentBlock::Document {
                        media_type: "application/pdf".into(),
                        data: "not text".into(),
                    }],
                ),
            ],
            ..Session::default()
        };
        let actual: Vec<_> = entries(&session)
            .into_iter()
            .map(|e| (e.kind, e.text))
            .collect();
        assert_eq!(
            actual,
            [
                (TranscriptKind::User, "/example --brief".into()),
                (TranscriptKind::ToolResult, "local output".into()),
                (TranscriptKind::ToolResult, "result".into()),
            ]
        );
    }
}
