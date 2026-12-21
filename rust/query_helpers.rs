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
        if self.has_native_prefix()
            || turn
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
        {
            message.content.splice(0..0, self.take_ordered_prefix());
            self.text = None;
            return message;
        }
        let prefix: String = self
            .request_history
            .drain(..)
            .filter(|message| message.role == "assistant")
            .flat_map(|message| message.content)
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text),
                _ => None,
            })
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
        if self.has_native_prefix()
            || turn
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
        {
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
        if turn
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
        {
            self.request_history.push(turn.assistant_message());
        }
    }

    fn has_native_prefix(&self) -> bool {
        self.request_history
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)))
    }

    fn take_ordered_prefix(&mut self) -> Vec<ContentBlock> {
        self.request_history
            .drain(..)
            .filter(|message| message.role == "assistant")
            .flat_map(|message| message.content)
            .collect()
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
