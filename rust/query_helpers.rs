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
    // Only text already folded into a tool turn. Pending fragments still live
    // in request_history and must not be counted a second time at finish.
    prior_tool_text: Option<String>,
}

impl OutputContinuation {
    pub(crate) fn is_active(&self) -> bool {
        self.prior_tool_text.is_some()
    }

    pub(crate) fn awaiting_fragment(&self) -> bool {
        !self.request_history.is_empty()
    }

    pub(crate) fn append_to_request(&self, request: &mut Vec<RichMessage>) {
        request.extend_from_slice(&self.request_history);
    }

    pub(crate) fn retain_cut(&mut self, turn: &ProviderTurn, instruction: &str) {
        self.prior_tool_text.get_or_insert_with(String::new);
        if !turn.content.is_empty() {
            self.request_history.push(turn.assistant_message());
        }
        self.request_history
            .push(RichMessage::meta_user(instruction));
    }

    pub(crate) fn tool_message(&mut self, turn: &ProviderTurn) -> RichMessage {
        let mut message = turn.assistant_message();
        self.fold_fragments(&mut message.content);
        if let Some(text) = &mut self.prior_tool_text {
            for block in &message.content {
                if let ContentBlock::Text(fragment) = block {
                    text.push_str(fragment);
                }
            }
        }
        message
    }

    pub(crate) fn finish(&mut self, turn: &mut ProviderTurn) {
        self.fold_fragments(&mut turn.content);
        if let Some(prefix) = self.prior_tool_text.take() {
            prepend_text(&mut turn.content, prefix);
        }
    }

    /// The CLI displays one answer. The provider has already seen each tool
    /// fragment before its receipt and only needs the final suffix here.
    pub(crate) fn finish_for_history(
        &mut self,
        turn: &mut ProviderTurn,
        history: &mut [RichMessage],
    ) -> RichMessage {
        self.fold_fragments(&mut turn.content);
        let Some(prefix) = self.prior_tool_text.take().filter(|text| !text.is_empty()) else {
            return turn.assistant_message();
        };
        // Compaction may already have removed an earlier tool turn. Only
        // split the visible projection when the complete prefix is present.
        let boundary = history.iter().rposition(|message| {
            if message.role == "assistant" {
                return message.is_meta != Some(true)
                    || !message.content.iter().any(|b| matches!(b, ContentBlock::ToolUse(_)));
            }
            message.role == "user"
                && message.is_meta != Some(true)
                && matches!(message.content.first(), Some(ContentBlock::Text(_)))
        });
        let tools = &mut history[boundary.map_or(0, |i| i + 1)..];
        let mut fragments = tools
            .iter()
            .filter(|message| message.role == "assistant")
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            });
        let complete = fragments
            .try_fold(prefix.as_str(), |rest, fragment| rest.strip_prefix(fragment))
            == Some("");
        let suffix = (complete && has_visible_answer(turn)).then(|| turn.assistant_message());
        if suffix.is_none() {
            // A blank terminal row disappears on resume and makes the last
            // receipt look interrupted. Give the terminal row the entire
            // answer in this case, keeping every call and receipt in place.
            for message in tools.iter_mut().filter(|message| message.role == "assistant") {
                message.content.retain(|b| !matches!(b, ContentBlock::Text(_)));
                message.is_meta = None;
            }
        }
        prepend_text(&mut turn.content, prefix);
        suffix.unwrap_or_else(|| turn.assistant_message())
    }

    /// A capped child can end on a tool turn before a final reply calls finish().
    /// Its visible text has already been folded into the completed tool turns.
    pub(crate) fn into_truncated_tool_text(self) -> Option<String> {
        self.prior_tool_text.filter(|text| !text.is_empty())
    }

    // Keep native Responses items in provider order and in exactly one turn.
    // Synthetic resume instructions belong only to the requests that used them.
    fn fold_fragments(&mut self, content: &mut Vec<ContentBlock>) {
        if self.request_history.is_empty() {
            return;
        }
        let pending = self
            .request_history
            .iter()
            .flat_map(|message| &message.content);
        let native = content
            .iter()
            .chain(pending)
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)));
        let fragments = self
            .request_history
            .drain(..)
            .filter(|message| message.role == "assistant")
            .flat_map(|message| message.content);
        if native {
            content.splice(0..0, fragments);
            return;
        }
        let prefix = fragments
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        prepend_text(content, prefix);
    }

    pub(crate) fn retain_native(&mut self, turn: &ProviderTurn) {
        if turn
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
        {
            self.request_history.push(turn.assistant_message());
        }
    }
}

/// A complete Anthropic native-only response retained with the exact internal
/// recovery user message. Keep its response boundary and original block order;
/// it must not be flattened into the next response's signed thinking sequence.
pub(crate) fn is_anthropic_recovery_pair(
    message: &RichMessage,
    next: Option<&RichMessage>,
) -> bool {
    message.role == "assistant"
        && !message.content.is_empty()
        && message.content.iter().all(|block| {
            matches!(
                block,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        })
        && next.is_some_and(|next| {
            next.role == "user"
                && next.is_meta == Some(true)
                && matches!(next.content.as_slice(), [ContentBlock::Text(text)]
                if text == CONTINUE_TASK_REQUEST || text == FINAL_ANSWER_REQUEST)
        })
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
        ContentBlock::Thinking {
            thinking,
            signature,
        } => !thinking.trim().is_empty() || !signature.is_empty(),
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
    /// The recovery instruction is already in the rich conversation or the
    /// pending continuation. Still apply Requested tool rules on retries.
    RequestedWithHistory,
    Used,
}

impl FinalAnswerRecovery {
    fn requires_structured_output(options: &RichOptions, has_completed_tools: bool) -> bool {
        has_completed_tools
            && options
                .tools
                .iter()
                .any(|tool| tool.name == "StructuredOutput")
    }

    fn instruction(structured_output: bool) -> RichMessage {
        RichMessage::meta_user(if structured_output {
            FINAL_ANSWER_REQUEST
        } else {
            CONTINUE_TASK_REQUEST
        })
    }

    /// A cut reply followed this request's instruction. Keep the instruction
    /// before the fragment, even if the request is rebuilt after compaction.
    pub(crate) fn retain_before_cut(
        &mut self,
        continuation: &mut OutputContinuation,
        options: &RichOptions,
        has_completed_tools: bool,
    ) {
        if matches!(self, Self::Requested) {
            let structured_output = Self::requires_structured_output(options, has_completed_tools);
            continuation
                .request_history
                .push(Self::instruction(structured_output));
            *self = Self::RequestedWithHistory;
        }
    }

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
            let structured_output = Self::requires_structured_output(options, has_completed_tools);
            if structured_output {
                options.tools.retain(|tool| tool.name == "StructuredOutput");
                if options.tools.is_empty()
                    || !matches!(
                        options.tool_choice.as_deref(),
                        Some("StructuredOutput" | "none")
                    )
                {
                    options.tool_choice = None;
                }
            } else if has_completed_tools {
                options.tool_choice = None;
            }
            if matches!(self, Self::Requested) {
                history.push(Self::instruction(structured_output));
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
        let structured_output = Self::requires_structured_output(options, has_completed_tools);
        let history = vec![
            turn.assistant_message(),
            Self::instruction(structured_output),
        ];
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
mod continuation_tests {
    use super::*;
    use crate::api::{OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE, ResponsesReasoningItem};
    use crate::tools::{ToolCall, ToolDefinition};
    use serde_json::json;

    fn cut(text: &str) -> ProviderTurn {
        ProviderTurn {
            content: vec![ContentBlock::Text(text.into())],
            status: TurnStatus::Incomplete("max_output_tokens".into()),
            stop_reason: Some("max_tokens".into()),
            tool_calls: Vec::new(),
            usage: None,
            message_id: None,
        }
    }

    #[test]
    fn native_tool_turn_preserves_visible_prefix_and_item_order_across_cuts() {
        let reasoning = |id: &str| {
            ContentBlock::ResponsesReasoning(
                ResponsesReasoningItem::received(&json!({
                    "type": "reasoning", "id": id, "encrypted_content": "fixture"
                }))
                .unwrap(),
            )
        };
        let mut continuation = OutputContinuation::default();
        let mut first = cut("开头");
        first.content.insert(0, reasoning("rs_first"));
        continuation.retain_cut(&first, OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE);

        let call = ToolCall {
            id: "read-1".into(),
            name: "Read".into(),
            input: json!({}),
        };
        let tool = ProviderTurn {
            content: vec![
                reasoning("rs_tool"),
                ContentBlock::Text(" before tool".into()),
                ContentBlock::ToolUse(call.clone()),
            ],
            tool_calls: vec![call],
            stop_reason: Some("tool_use".into()),
            status: TurnStatus::Completed,
            usage: None,
            message_id: None,
        };
        let message = continuation.tool_message(&tool);
        assert_eq!(message.content, [first.content, tool.content].concat());
        assert!(continuation.is_active());
        assert!(!continuation.awaiting_fragment());

        continuation.retain_cut(&cut(" after tool"), OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE);
        let mut answer = ProviderTurn {
            content: vec![reasoning("rs_final"), ContentBlock::Text(" 末尾".into())],
            status: TurnStatus::Completed,
            stop_reason: Some("end_turn".into()),
            tool_calls: Vec::new(),
            usage: None,
            message_id: None,
        };
        continuation.finish(&mut answer);
        assert_eq!(answer.text(), "开头 before tool after tool 末尾");
        assert_eq!(answer.content[1], reasoning("rs_final"));
        assert_eq!(answer.content.len(), 3);
        assert!(!continuation.is_active());
        assert!(!continuation.awaiting_fragment());
    }

    #[test]
    fn tool_prefix_is_visible_once_after_two_resumes_even_with_a_blank_tail() {
        use crate::api::Message;
        use crate::tools::ToolResult;
        for suffix in ["末尾", "", "   "] {
            let mut continuation = OutputContinuation::default();
            let mut history = vec![RichMessage::user("start")];
            for id in ["first", "second"] {
                continuation.retain_cut(&cut("开头"), OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE);
                let call = ToolCall {
                    id: id.into(),
                    name: "Read".into(),
                    input: json!({}),
                };
                let mut tool = cut("工具");
                tool.status = TurnStatus::Completed;
                tool.stop_reason = Some("tool_use".into());
                tool.content.push(ContentBlock::ToolUse(call.clone()));
                tool.tool_calls.push(call);
                let mut message = continuation.tool_message(&tool);
                message.is_meta = Some(true);
                history.push(message);
                history.push(RichMessage::tool_results([ToolResult::success(id, "ok")]));
            }
            let mut answer = cut(suffix);
            answer.status = TurnStatus::Completed;
            answer.stop_reason = Some("end_turn".into());
            answer.usage = Some(json!({"input_tokens": 13, "output_tokens": 7}));
            let replay = continuation.finish_for_history(&mut answer, &mut history);
            assert_eq!(answer.usage, Some(json!({"input_tokens": 13, "output_tokens": 7})));
            assert_eq!(answer.text(), format!("开头工具开头工具{suffix}"));
            history.push(replay);
            let messages = [Message::user("start"), Message::assistant(answer.text())];
            for _ in 0..2 {
                let resumed = crate::session::deserialize_messages_for_resume(&messages, &history);
                assert_eq!(resumed.rich_history, history);
                assert_eq!(resumed.messages.len(), 2);
                assert!(crate::tool_pairing::is_tool_result_pairing_valid(&history));
                let text: String = history
                    .iter()
                    .filter(|row| row.role == "assistant")
                    .flat_map(|row| &row.content)
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(text, answer.text());
                history = resumed.rich_history;
            }
        }
    }

    #[test]
    fn follow_up_instruction_stays_before_all_cut_replies() {
        let mut recovery = FinalAnswerRecovery::Requested;
        let mut continuation = OutputContinuation::default();
        let mut options = RichOptions {
            tools: vec![ToolDefinition::new("StructuredOutput", "answer", json!({}))],
            ..RichOptions::default()
        };
        let mut expected = vec![RichMessage::meta_user(FINAL_ANSWER_REQUEST)];
        for text in ["part 1", "part 2"] {
            let turn = cut(text);
            let resume = turn.status.output_limit_recovery().unwrap();
            recovery.retain_before_cut(&mut continuation, &options, true);
            continuation.retain_cut(&turn, resume);
            expected.push(turn.assistant_message());
            expected.push(RichMessage::meta_user(resume));

            let mut request = Vec::new();
            continuation.append_to_request(&mut request);
            options
                .tools
                .push(ToolDefinition::new("Read", "read", json!({})));
            recovery.prepare(&mut request, &mut options, true);
            assert_eq!(request, expected);
            assert!(!recovery.allows_call("Read", &options));
        }
    }
}
