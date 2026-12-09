//! Final-answer recovery and validation shared by the query loops and output writer.
use crate::api::{ContentBlock, ProviderTurn, RichMessage, RichOptions, TurnStatus};

const FINAL_ANSWER_REQUEST: &str = "Please give the user your final answer now, using the information and tool results already available.";
const CONTINUE_TASK_REQUEST: &str = "Continue the user's task. If you need an available tool to do the work, call it now. Otherwise, give the user your final answer.";

/// A provider can stop halfway through a sentence at its output limit. Keep
/// the continuation exchange on the request side until the logical assistant
/// message is complete. The user's transcript then has one answer and no
/// fabricated user turn telling the assistant to continue.
#[derive(Default)]
pub(crate) struct OutputContinuation {
    request_history: Vec<RichMessage>,
    text: Option<String>,
}

impl OutputContinuation {
    pub(crate) fn is_active(&self) -> bool {
        self.text.is_some()
    }

    pub(crate) fn awaiting_fragment(&self) -> bool {
        !self.request_history.is_empty()
    }

    pub(crate) fn append_to_request(&self, request: &mut Vec<RichMessage>) {
        request.extend_from_slice(&self.request_history);
    }

    pub(crate) fn retain_cut(&mut self, turn: &ProviderTurn, instruction: &str) {
        self.text
            .get_or_insert_with(String::new)
            .push_str(&turn.text());
        if !turn.content.is_empty() {
            self.request_history.push(turn.assistant_message());
        }
        self.request_history
            .push(RichMessage::meta_user(instruction));
    }

    pub(crate) fn tool_message(&mut self, turn: &ProviderTurn) -> RichMessage {
        let mut message = turn.assistant_message();
        if self.has_native_prefix() || turn.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))) {
            message.content.splice(0..0, self.take_ordered_prefix());
            self.text = None;
            return message;
        }
        let prefix: String = self.request_history.drain(..)
            .filter(|message| message.role == "assistant")
            .flat_map(|message| message.content)
            .filter_map(|block| match block { ContentBlock::Text(text) => Some(text), _ => None })
            .collect();
        if let Some(text) = &mut self.text {
            text.push_str(&turn.text());
            // Fold the real fragments into the call that completed them. The
            // synthetic resume prompts are local to the requests that needed them.
            prepend_text(&mut message.content, prefix);
        }
        message
    }

    pub(crate) fn finish(&mut self, turn: &mut ProviderTurn) {
        if self.has_native_prefix() || turn.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))) {
            turn.content.splice(0..0, self.take_ordered_prefix());
            self.text = None;
            return;
        }
        if let Some(prefix) = self.text.take() {
            prepend_text(&mut turn.content, prefix);
        }
        self.request_history.clear();
    }

    pub(crate) fn retain_native(&mut self, turn: &ProviderTurn) {
        if turn.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))) {
            self.request_history.push(turn.assistant_message());
        }
    }

    fn has_native_prefix(&self) -> bool {
        self.request_history.iter().flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
    }

    fn take_ordered_prefix(&mut self) -> Vec<ContentBlock> {
        self.request_history.drain(..).filter(|message| message.role == "assistant")
            .flat_map(|message| message.content).collect()
    }
}

/// A complete Anthropic native-only response retained with the exact internal
/// recovery user message. Keep its response boundary and original block order;
/// it must not be flattened into the next response's signed thinking sequence.
pub(crate) fn is_anthropic_recovery_pair(message: &RichMessage, next: Option<&RichMessage>) -> bool {
    message.role == "assistant"
        && !message.content.is_empty()
        && message.content.iter().all(|block| matches!(block,
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
        ))
        && next.is_some_and(|next| next.role == "user" && next.is_meta == Some(true)
            && matches!(next.content.as_slice(), [ContentBlock::Text(text)]
                if text == CONTINUE_TASK_REQUEST || text == FINAL_ANSWER_REQUEST))
}

fn prepend_text(blocks: &mut Vec<ContentBlock>, mut prefix: String) {
    if prefix.is_empty() {
        return;
    }
    // Keep the provider's signed thinking at the start of its original turn.
    let position = blocks
        .iter()
        .position(|block| matches!(block, ContentBlock::Text(_) | ContentBlock::ToolUse(_)))
        .unwrap_or(blocks.len());
    if let Some(ContentBlock::Text(suffix)) = blocks.get_mut(position) {
        prefix.push_str(suffix);
        *suffix = prefix;
    } else {
        blocks.insert(position, ContentBlock::Text(prefix));
    }
}

fn has_visible_answer(turn: &ProviderTurn) -> bool {
    turn.content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(text) if !text.trim().is_empty()))
}

fn has_reasoning(turn: &ProviderTurn) -> bool {
    turn.content.iter().any(|block| match block {
        ContentBlock::Reasoning(text) => !text.trim().is_empty(),
        ContentBlock::Thinking { thinking, signature } => !thinking.trim().is_empty() || !signature.is_empty(),
        ContentBlock::RedactedThinking { data } => !data.is_empty(),
        ContentBlock::ResponsesReasoning(_) => true,
        _ => false,
    }) || crate::tokens::ReportedOutputUsage::from_usage(turn.usage.as_ref())
        .reasoning
        .is_some_and(|n| n > 0)
}

/// One attempt per user prompt to turn a reasoning-only response into
/// continued work or a final answer.
#[derive(Default)]
pub(crate) enum FinalAnswerRecovery {
    #[default]
    Available,
    Requested,
    /// The recovery instruction is already in the rich conversation, following
    /// a separate complete Anthropic response. Still apply Requested tool rules.
    RequestedWithHistory,
    Used,
}

impl FinalAnswerRecovery {
    pub(crate) fn prepare(
        &self,
        history: &mut Vec<RichMessage>,
        options: &mut RichOptions,
        has_completed_tools: bool,
    ) {
        if matches!(self, Self::Requested | Self::RequestedWithHistory) {
            // A tool receipt does not mean the task is finished: a model can
            // read a file, stop without text, and still owe the edit. Keep the
            // normal tool pool so this recovery can continue the task. The
            // synthetic structured-output tool is the one exception: under
            // --json-schema only that call may terminate the run.
            let structured_output = has_completed_tools
                && options
                    .tools
                    .iter()
                    .any(|tool| tool.name == "StructuredOutput");
            let instruction = if structured_output {
                options.tools.retain(|tool| tool.name == "StructuredOutput");
                if options.tools.is_empty()
                    || !matches!(
                        options.tool_choice.as_deref(),
                        Some("StructuredOutput" | "none")
                    )
                {
                    options.tool_choice = None;
                }
                FINAL_ANSWER_REQUEST
            } else {
                if has_completed_tools {
                    options.tool_choice = None;
                }
                CONTINUE_TASK_REQUEST
            };
            if matches!(self, Self::Requested) {
                history.push(RichMessage::meta_user(instruction));
            }
        }
    }

    pub(crate) fn allows_call(&self, name: &str, options: &RichOptions) -> bool {
        !matches!(self, Self::Requested | Self::RequestedWithHistory)
            || (options.tools.iter().any(|tool| tool.name == name)
                && match options.tool_choice.as_deref() {
                    None | Some("auto" | "required") => true,
                    Some("none") => false,
                    Some(chosen) => chosen == name,
                })
    }

    /// Commit only the complete native-only recovery exchange. Output-limit
    /// fragments keep their existing continuation path; this method never
    /// combines thinking blocks produced by distinct provider requests.
    pub(crate) fn take_anthropic_recovery_history(
        &mut self,
        turn: &ProviderTurn,
        options: &RichOptions,
        has_completed_tools: bool,
        continuation_pending: bool,
    ) -> Option<Vec<RichMessage>> {
        if !matches!(self, Self::Requested) || continuation_pending {
            return None;
        }
        let mut history = vec![turn.assistant_message()];
        self.prepare(&mut history, &mut options.clone(), has_completed_tools);
        if !is_anthropic_recovery_pair(&history[0], history.get(1)) {
            return None;
        }
        *self = Self::RequestedWithHistory;
        Some(history)
    }

    pub(crate) fn observe(
        &mut self,
        turn: &ProviderTurn,
        options: &RichOptions,
        continuation_pending: bool,
    ) -> anyhow::Result<bool> {
        let requested = matches!(self, Self::Requested | Self::RequestedWithHistory);
        if turn
            .tool_calls
            .iter()
            .any(|call| !self.allows_call(&call.name, options))
        {
            anyhow::bail!("The provider requested another tool while preparing the final answer.");
        }
        if requested {
            *self = Self::Used;
        }
        if !turn.tool_calls.is_empty() || has_visible_answer(turn) {
            return Ok(false);
        }
        let completed = turn.status == TurnStatus::Completed
            && matches!(turn.stop_reason.as_deref(), Some("end_turn") | None);
        let empty_continuation = continuation_pending && completed;
        if !completed || !(requested || has_reasoning(turn) || empty_continuation) {
            return Ok(false);
        }
        if !matches!(self, Self::Available) {
            anyhow::bail!(
                "The provider returned no final answer after a follow-up request. Try a lower reasoning effort or increase the output token limit."
            );
        }
        *self = Self::Requested;
        Ok(true)
    }
}

/// Accept a visible answer or a genuinely empty `end_turn` drain
/// (`queryHelpers.ts:83-93`). A model that only reasoned still owes an answer.
pub fn is_result_successful(turn: &ProviderTurn) -> bool {
    if !matches!(turn.status, TurnStatus::Completed) || !turn.tool_calls.is_empty() {
        return false;
    }
    if has_visible_answer(turn) {
        return true;
    }
    turn.stop_reason.as_deref() == Some("end_turn") && !has_reasoning(turn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ContentBlock;

    #[test]
    fn native_reasoning_survives_cut_and_reasoning_only_recovery_exactly_once() {
        let raw = serde_json::json!({"type":"reasoning","id":"rs-cut","summary":[],"encrypted_content":"opaque-cut"});
        let native = ContentBlock::ResponsesReasoning(crate::api::ResponsesReasoningItem::received(&raw).unwrap());
        let turn = completed(vec![native.clone()], Some("end_turn"));
        assert!(!is_result_successful(&turn));
        let mut recovery = FinalAnswerRecovery::default();
        assert!(recovery.observe(&turn, &RichOptions::default(), false).unwrap());
        let mut continuation = OutputContinuation::default();
        continuation.retain_native(&turn);
        let mut request = Vec::new();
        continuation.append_to_request(&mut request);
        assert_eq!(request.len(), 1);
        let tools = completed(vec![ContentBlock::ToolUse(crate::tools::ToolCall { id: "call-cut".into(), name: "Read".into(), input: serde_json::json!({}) })], Some("tool_use"));
        let stored = continuation.tool_message(&tools);
        assert_eq!(stored.content[0], native);
        let mut next = Vec::new();
        continuation.append_to_request(&mut next);
        assert!(next.is_empty());
        let mut final_turn = completed(vec![ContentBlock::Text("done".into())], Some("end_turn"));
        continuation.finish(&mut final_turn);
        assert!(!final_turn.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_))));
    }

    #[test]
    fn anthropic_reasoning_only_recovery_preserves_signed_and_redacted_blocks_once() {
        let signed = ContentBlock::Thinking {
            thinking: "plan the requested Read".into(),
            signature: "sig-recovery-exact".into(),
        };
        let redacted = ContentBlock::RedactedThinking { data: "opaque-recovery-exact".into() };
        let omitted = ContentBlock::Thinking { thinking: String::new(), signature: "sig-omitted".into() };
        for prefix in [vec![signed.clone()], vec![redacted.clone()], vec![signed, redacted], vec![omitted]] {
            for tool in [false, true] {
                let turn = completed(prefix.clone(), Some("end_turn"));
                let mut recovery = FinalAnswerRecovery::default();
                let mut options = RichOptions::default();
                assert!(recovery.observe(&turn, &options, false).unwrap());
                let request = recovery.take_anthropic_recovery_history(&turn, &options, false, false).unwrap();
                let mut additions = Vec::new();
                let mut continuation = OutputContinuation::default();
                continuation.append_to_request(&mut additions);
                recovery.prepare(&mut additions, &mut options, false);
                assert!(additions.is_empty(), "the instruction must not be appended twice");
                let mut request = request;
                recovery.prepare(&mut request, &mut options, false);
                assert_eq!(request.len(), 2);
                assert_eq!(request[0].role, "assistant");
                assert_eq!(request[0].content, turn.content);
                assert_eq!(request[1].is_meta, Some(true));
                let suffix = if tool {
                    ContentBlock::ToolUse(crate::tools::ToolCall {
                        id: "call-after-thinking".into(), name: "Read".into(),
                        input: serde_json::json!({"file_path":"note.txt"}),
                    })
                } else { ContentBlock::Text("Complete.".into()) };
                let mut follow_up = completed(vec![suffix.clone()], Some(if tool { "tool_use" } else { "end_turn" }));
                let actual = if tool {
                    continuation.tool_message(&follow_up).content
                } else {
                    continuation.finish(&mut follow_up);
                    continuation.finish(&mut follow_up);
                    follow_up.content
                };
                assert_eq!(actual, vec![suffix]);
                assert_eq!(request[0].content, prefix, "native response keeps its own boundary");
                let mut next = Vec::new();
                continuation.append_to_request(&mut next);
                assert!(next.is_empty(), "native prefix must be consumed only once");
            }
        }
    }

    #[test]
    fn native_cut_keeps_text_between_distinct_reasoning_items_in_order() {
        let native = |id: &str| ContentBlock::ResponsesReasoning(crate::api::ResponsesReasoningItem::received(
            &serde_json::json!({"type":"reasoning","id":id,"summary":[],"encrypted_content":format!("opaque-{id}")})
        ).unwrap());
        let first = native("rs-first");
        let second = native("rs-second");
        let mut continuation = OutputContinuation::default();
        continuation.retain_cut(&completed(vec![first.clone(), ContentBlock::Text("prefix".into())], Some("max_tokens")), "resume");
        let mut final_turn = completed(vec![second.clone(), ContentBlock::Text("suffix".into())], Some("end_turn"));
        continuation.finish(&mut final_turn);
        assert_eq!(final_turn.content, vec![first, ContentBlock::Text("prefix".into()), second, ContentBlock::Text("suffix".into())]);
        assert_eq!(final_turn.text(), "prefixsuffix");
    }

    #[test]
    fn text_only_cut_before_native_final_or_tool_keeps_original_item_order() {
        let native = ContentBlock::ResponsesReasoning(crate::api::ResponsesReasoningItem::received(
            &serde_json::json!({"type":"reasoning","id":"rs-new","summary":[],"encrypted_content":"opaque-new"})
        ).unwrap());
        for tool in [false,true] {
            let mut continuation = OutputContinuation::default();
            continuation.retain_cut(&completed(vec![ContentBlock::Text("prefix".into())], Some("max_tokens")), "resume");
            let mut blocks = vec![native.clone(),ContentBlock::Text("suffix".into())];
            if tool {
                blocks.push(ContentBlock::ToolUse(crate::tools::ToolCall {id:"call-order".into(),name:"Read".into(),input:serde_json::json!({})}));
            }
            let mut turn = completed(blocks,Some(if tool {"tool_use"} else {"end_turn"}));
            let output = if tool { continuation.tool_message(&turn).content } else {continuation.finish(&mut turn); turn.content};
            assert!(matches!(&output[0],ContentBlock::Text(text) if text == "prefix"));
            assert_eq!(output[1],native);
            assert!(matches!(&output[2],ContentBlock::Text(text) if text == "suffix"));
        }
    }

    fn completed(content: Vec<ContentBlock>, stop_reason: Option<&str>) -> ProviderTurn {
        ProviderTurn {
            message_id: None,
            content,
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: stop_reason.map(str::to_owned),
            status: TurnStatus::Completed,
        }
    }

    #[test]
    fn a_completed_turn_with_text_is_successful() {
        let turn = completed(vec![ContentBlock::Text("answer".into())], Some("end_turn"));
        assert!(is_result_successful(&turn));
        // Legacy's stopReason carve-out is not the only success shape: text is
        // successful even when the provider reports no stop reason.
        let turn = completed(vec![ContentBlock::Text("answer".into())], None);
        assert!(is_result_successful(&turn));
    }

    #[test]
    fn an_empty_end_turn_is_the_legacy_carve_out() {
        assert!(is_result_successful(&completed(
            Vec::new(),
            Some("end_turn")
        )));
        // Any other stop reason still needs content.
        assert!(!is_result_successful(&completed(
            Vec::new(),
            Some("max_tokens")
        )));
        assert!(!is_result_successful(&completed(Vec::new(), None)));
    }

    #[test]
    fn continuation_keeps_text_returned_with_a_tool_call_and_finishes_once() {
        let mut continuation = OutputContinuation::default();
        continuation.retain_cut(
            &completed(vec![ContentBlock::Text("<svg>".into())], Some("max_tokens")),
            "resume",
        );
        let tool_turn = completed(
            vec![
                ContentBlock::Text("鹈鹕</svg>".into()),
                ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "draw-page".into(),
                    name: "Write".into(),
                    input: serde_json::json!({"file_path":"index.html"}),
                }),
            ],
            Some("tool_calls"),
        );
        let history = continuation.tool_message(&tool_turn);
        assert!(
            matches!(history.content.first(), Some(ContentBlock::Text(text)) if text == "<svg>鹈鹕</svg>")
        );
        assert_eq!(tool_turn.text(), "鹈鹕</svg>");
        let mut final_turn = completed(
            vec![ContentBlock::Text("Complete.".into())],
            Some("end_turn"),
        );
        continuation.finish(&mut final_turn);
        continuation.finish(&mut final_turn);
        assert_eq!(final_turn.text(), "<svg>鹈鹕</svg>Complete.");
        assert!(!continuation.is_active());
    }

    #[test]
    fn final_answer_recovery_recognizes_private_reasoning_and_rejects_a_second_empty_reply() {
        let stop = Some("end_turn");
        let mut hidden = completed(vec![ContentBlock::Text(" \n".into())], stop);
        for detail in ["completion_tokens_details", "output_tokens_details"] {
            hidden.usage = Some(serde_json::json!({(detail): {"reasoning_tokens": 17}}));
            assert!(!is_result_successful(&hidden));
            let options = RichOptions::default();
            let mut recovery = FinalAnswerRecovery::default();
            assert!(recovery.observe(&hidden, &options, false).unwrap());
            assert!(
                recovery
                    .observe(&completed(Vec::new(), stop), &options, false)
                    .is_err()
            );
        }
        for reason in ["max_output_tokens", "max_tokens", "length"] {
            hidden.status = TurnStatus::Incomplete(reason.into());
            let mut recovery = FinalAnswerRecovery::default();
            assert!(
                !recovery
                    .observe(&hidden, &RichOptions::default(), false)
                    .unwrap(),
                "an output-limit cut is resumed by the continuation path, not converted into a final-answer request"
            );
        }
        let drain = completed(Vec::new(), stop);
        assert!(is_result_successful(&drain));
        assert!(
            !FinalAnswerRecovery::default()
                .observe(&drain, &RichOptions::default(), false)
                .unwrap()
        );
    }

    #[test]
    fn a_final_answer_retry_preserves_effort_and_permits_only_the_output_schema() {
        let thinking = completed(
            vec![ContentBlock::Reasoning("draft".into())],
            Some("end_turn"),
        );
        let mut recovery = FinalAnswerRecovery::default();
        let mut options = RichOptions {
            reasoning_effort: Some("max".into()),
            tools: ["Read", "StructuredOutput"]
                .map(|name| {
                    crate::tools::ToolDefinition::new(
                        name,
                        "",
                        serde_json::json!({"type":"object"}),
                    )
                })
                .into(),
            ..RichOptions::default()
        };
        assert!(recovery.observe(&thinking, &options, false).unwrap());
        let mut wire = vec![RichMessage::user("hi")];
        recovery.prepare(&mut wire, &mut options, true);
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[1].is_meta, Some(true));
        assert_eq!(options.reasoning_effort.as_deref(), Some("max"));
        assert!(!recovery.allows_call("Read", &options));
        assert!(recovery.allows_call("StructuredOutput", &options));
        let mut unexpected = thinking;
        unexpected.tool_calls.push(crate::tools::ToolCall {
            id: "replayed".into(),
            name: "Read".into(),
            input: serde_json::json!({}),
        });
        assert!(recovery.observe(&unexpected, &options, false).is_err());
        assert!(
            !FinalAnswerRecovery::default()
                .observe(&unexpected, &options, false)
                .unwrap()
        );
    }

    #[test]
    fn recovery_before_any_tool_result_keeps_the_callers_tool_choice() {
        let retry = FinalAnswerRecovery::Requested;
        let tools: Vec<_> = ["Read", "Write", "StructuredOutput"]
            .map(|name| {
                crate::tools::ToolDefinition::new(name, "", serde_json::json!({"type":"object"}))
            })
            .into();
        for choice in [
            None,
            Some("auto"),
            Some("none"),
            Some("required"),
            Some("Read"),
            Some("StructuredOutput"),
        ] {
            let mut options = RichOptions {
                tools: tools.clone(),
                tool_choice: choice.map(str::to_owned),
                ..RichOptions::default()
            };
            let mut history = vec![RichMessage::user("create the artifact")];
            retry.prepare(&mut history, &mut options, false);
            assert_eq!(options.tool_choice.as_deref(), choice);
            assert_eq!(options.tools, tools);
            assert_eq!(history.last().unwrap().is_meta, Some(true));
            let accepts_any = matches!(choice, None | Some("auto" | "required"));
            for tool in &tools {
                assert_eq!(
                    retry.allows_call(&tool.name, &options),
                    accepts_any || choice == Some(tool.name.as_str())
                );
            }
            assert!(!retry.allows_call("Unadvertised", &options));
        }
    }

    #[test]
    fn recovery_after_a_tool_result_keeps_the_normal_tool_pool() {
        let retry = FinalAnswerRecovery::Requested;
        let tools: Vec<_> = ["Read", "Write", "Edit"]
            .map(|name| {
                crate::tools::ToolDefinition::new(name, "", serde_json::json!({"type":"object"}))
            })
            .into();
        let mut options = RichOptions {
            tools: tools.clone(),
            tool_choice: Some("Read".into()),
            ..RichOptions::default()
        };
        let mut history = vec![RichMessage::user("fix the bug")];
        retry.prepare(&mut history, &mut options, true);
        assert_eq!(
            options.tools, tools,
            "a completed read must not strip the edit tools the task still needs"
        );
        assert_eq!(
            options.tool_choice, None,
            "the previous forced choice must not pin the recovery to the same tool"
        );
        assert!(matches!(
            history.last(),
            Some(message)
                if message.is_meta == Some(true)
                    && matches!(
                        &message.content[..],
                        [ContentBlock::Text(text)]
                            if text == CONTINUE_TASK_REQUEST
                    )
        ));
    }

    #[test]
    fn pending_tool_calls_and_failed_turns_are_not_results() {
        let mut with_tools = completed(Vec::new(), Some("end_turn"));
        with_tools.tool_calls.push(crate::tools::ToolCall {
            id: "t1".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "x"}),
        });
        assert!(!is_result_successful(&with_tools));

        let mut failed = completed(Vec::new(), Some("end_turn"));
        failed.status = TurnStatus::Failed("boom".into());
        assert!(!is_result_successful(&failed));
    }
}
