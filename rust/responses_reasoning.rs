use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{ContentBlock, ProviderKind, ProviderTurn, RichMessage};

#[derive(Clone, Copy, Debug)]
pub struct ResponsesProtocolError(&'static str);

impl std::fmt::Display for ResponsesProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ResponsesProtocolError {}

pub(crate) fn protocol_error(message: &'static str) -> anyhow::Error {
    ResponsesProtocolError(message).into()
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesReasoningSource {
    endpoint_sha256: String,
    model: String,
}

impl std::fmt::Debug for ResponsesReasoningSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResponsesReasoningSource([redacted])")
    }
}

impl ResponsesReasoningSource {
    pub fn new(endpoint: &reqwest::Url, model: &str) -> Result<Self> {
        if endpoint.query().is_some() || endpoint.fragment().is_some()
            || !endpoint.username().is_empty() || endpoint.password().is_some()
        {
            bail!("Responses reasoning endpoint cannot contain credentials, a query, or a fragment");
        }
        if model.is_empty() || model.chars().any(char::is_whitespace) {
            bail!("Responses reasoning source requires a valid wire model");
        }
        let host = endpoint.host_str().context("Responses endpoint has no host")?;
        let identity = format!(
            "{}://{}:{}{}",
            endpoint.scheme(),
            host,
            endpoint.port_or_known_default().unwrap_or(0),
            endpoint.path()
        );
        Ok(Self {
            endpoint_sha256: format!("{:x}", Sha256::digest(identity.as_bytes())),
            model: model.to_owned(),
        })
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponsesReasoningItem {
    item: Value,
    source: Option<ResponsesReasoningSource>,
}

impl std::fmt::Debug for ResponsesReasoningItem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResponsesReasoningItem([opaque payload redacted])")
    }
}

impl ResponsesReasoningItem {
    pub fn unusable() -> Self {
        Self { item: Value::Null, source: None }
    }
    pub fn received(item: &Value) -> Result<Self> {
        let result = Self { item: item.clone(), source: None };
        result.validate()?;
        Ok(result)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.item.is_object() || self.item["type"] != "reasoning" {
            bail!("invalid native Responses reasoning item type");
        }
        if self.item.get("id").is_some_and(|id| !id.as_str().is_some_and(|id| !id.is_empty())) {
            bail!("invalid native Responses reasoning item identity");
        }
        if self.item.get("encrypted_content").is_some_and(|payload| !payload.is_null() && !payload.is_string()) {
            bail!("invalid native Responses opaque reasoning payload type");
        }
        if let Some(summary) = self.item.get("summary") {
            let parts = summary.as_array().context("invalid Responses reasoning summary")?;
            if parts.iter().any(|part| part["type"] != "summary_text" || !part["text"].is_string()) {
                bail!("invalid Responses reasoning summary part");
            }
        }
        Ok(())
    }

    pub fn id(&self) -> Option<&str> {
        self.item["id"].as_str()
    }

    pub fn merge_snapshot(&mut self, snapshot: &Self) -> Result<()> {
        for (key, value) in snapshot.item.as_object().context("invalid reasoning snapshot")? {
            if self.item.get(key).is_some_and(|previous| previous != value) {
            return Err(protocol_error("Responses reasoning snapshot conflicts with a completed item"));
            }
            self.item[key] = value.clone();
        }
        self.validate()
    }

    pub fn summary_text(&self) -> String {
        self.item["summary"].as_array().into_iter().flatten()
            .filter_map(|part| part["text"].as_str()).collect()
    }

    pub fn public_block(&self) -> Value {
        json!({"type":"thinking", "thinking":self.summary_text()})
    }

    pub fn replay_value(&self) -> Result<Value> {
        self.validate_replay_state()?;
        if self.source.is_none() {
            return Err(protocol_error("native Responses reasoning has no verified source; resume on its original route"));
        }
        Ok(self.item.clone())
    }

    fn validate_replay_state(&self) -> Result<()> {
        self.validate()?;
        if self.item.get("status").is_some_and(|status| status != "completed") {
            return Err(protocol_error("Responses reasoning item is not complete; opaque replay cannot be reconstructed"));
        }
        if !self.item["encrypted_content"].as_str().is_some_and(|payload| !payload.is_empty()) {
            return Err(protocol_error("Responses deployment returned no encrypted reasoning state; lossless stateless replay is unavailable"));
        }
        Ok(())
    }

    pub fn bind_received(&mut self, source: &ResponsesReasoningSource) -> Result<()> {
        self.validate()?;
        if self.source.as_ref().is_some_and(|saved| saved != source) {
            bail!("native Responses reasoning source changed");
        }
        self.source = Some(source.clone());
        Ok(())
    }

    pub fn check_source(&self, source: &ResponsesReasoningSource) -> Result<()> {
        if self.source.as_ref() != Some(source) {
            bail!("native Responses reasoning belongs to a different endpoint or model; continue on its original route or start a new conversation");
        }
        self.replay_value()?;
        Ok(())
    }

    pub fn storage_value(&self) -> Value {
        json!({"type":"codeness_responses_reasoning", "payload":self})
    }

    pub fn from_storage(value: &Value) -> Result<Self> {
        if value["type"] != "codeness_responses_reasoning" {
            bail!("invalid Responses reasoning storage envelope");
        }
        let item: Self = serde_json::from_value(value["payload"].clone())
            .map_err(|_| anyhow::anyhow!("invalid Responses reasoning storage payload"))?;
        item.validate()?;
        Ok(item)
    }

    pub fn estimated_serialized_tokens(&self) -> i64 {
        i64::try_from(self.item.to_string().len().div_ceil(3)).unwrap_or(i64::MAX)
    }
}

pub fn validate_history(messages: &[RichMessage], kind: ProviderKind, source: Option<&ResponsesReasoningSource>) -> Result<Vec<Value>> {
    let mut expected = Vec::new();
    let mut identities = std::collections::BTreeSet::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ResponsesReasoning(item) = block {
                if kind != ProviderKind::OpenAiResponses || message.role != "assistant" {
                    bail!("native Responses reasoning cannot be replayed by this provider or role");
                }
                item.check_source(source.context("native Responses reasoning source is unavailable")?)?;
                if let Some(id) = item.id() && !identities.insert(id) {
                    bail!("duplicate native Responses reasoning item in replay history");
                }
                expected.push(item.replay_value()?);
            }
        }
    }
    Ok(expected)
}

pub fn bind_turn(turn: &mut ProviderTurn, source: &ResponsesReasoningSource) -> Result<()> {
    validate_received_turn(turn)?;
    for block in &mut turn.content {
        if let ContentBlock::ResponsesReasoning(item) = block {
            item.bind_received(source)?;
        }
    }
    Ok(())
}

pub fn validate_received_turn(turn: &ProviderTurn) -> Result<()> {
    let mut identities = std::collections::BTreeSet::new();
    for block in &turn.content {
        if let ContentBlock::ResponsesReasoning(item) = block {
            item.validate()?;
            if let Some(id) = item.id() && !identities.insert(id) {
                return Err(protocol_error("duplicate native Responses reasoning identity in provider output"));
            }
            if turn.status == super::TurnStatus::Completed
                || !turn.tool_calls.is_empty()
            {
                item.validate_replay_state()?;
            }
        }
    }
    Ok(())
}

pub fn prepare_request(body: &mut Value) -> Result<()> {
    if body.get("previous_response_id").is_some() {
        bail!("previous_response_id cannot be combined with the full-history stateless Responses contract");
    }
    if body.get("store").is_some_and(|store| store != &Value::Bool(false)) {
        bail!("stateless Responses requires store:false; remove the conflicting extra-body override");
    }
    body["store"] = Value::Bool(false);
    let mut include = match body.get("include") {
        None => Vec::new(),
        Some(value) => value.as_array().filter(|values| values.iter().all(Value::is_string))
            .context("Responses include must be an array of strings")?.clone(),
    };
    if !include.iter().any(|value| value == "reasoning.encrypted_content") {
        include.push(json!("reasoning.encrypted_content"));
    }
    body["include"] = Value::Array(include);
    Ok(())
}

pub fn verify_final_input(body: &Value, expected: &[Value]) -> Result<()> {
    let items = body["input"].as_array().context("Responses input must be a history array")?;
    let has_native = expected.iter().any(|item| item["type"] == "reasoning");
    if (has_native && items != expected)
        || (!has_native && items.iter().any(|item| item["type"] == "reasoning"))
    {
        bail!("Responses extra-body input override changed native reasoning history");
    }
    Ok(())
}

pub fn public_jsonl_line(line: &[u8]) -> Result<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(line)
        .map_err(|_| anyhow::anyhow!("invalid agent output mirror JSONL record"))?;
    if let Some(message) = value.get_mut("message") {
        *message = public_message_value(message);
    } else {
        value = public_message_value(&value);
    }
    let mut output = serde_json::to_vec(&value).context("could not encode public agent output")?;
    output.push(b'\n');
    Ok(output)
}

pub fn public_message_value(value: &Value) -> Value {
    let assistant = value["role"] == "assistant" || value["type"] == "assistant";
    let mut output = value.clone();
    if let Some(blocks) = output.get_mut("content").and_then(Value::as_array_mut) {
        for block in blocks {
            if block["type"] == "codeness_responses_reasoning" {
                *block = if assistant {
                    ResponsesReasoningItem::from_storage(block).map(|item| item.public_block())
                        .unwrap_or_else(|_| json!({"type":"thinking","thinking":"[invalid native reasoning metadata omitted]"}))
                } else {
                    json!({"type":"text","text":"[native reasoning metadata omitted for invalid role]"})
                };
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_roundtrip_preserves_payload_and_redacts_debug() {
        let raw = json!({"type":"reasoning","id":"rs-test","summary":[],"encrypted_content":"opaque-canary"});
        let source = ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture").unwrap();
        let mut item = ResponsesReasoningItem::received(&raw).unwrap();
        item.bind_received(&source).unwrap();
        let restored = ResponsesReasoningItem::from_storage(&item.storage_value()).unwrap();
        assert_eq!(restored.replay_value().unwrap(), raw);
        assert!(!format!("{restored:?}").contains("opaque-canary"));
        assert!(!restored.public_block().to_string().contains("opaque-canary"));
        let other = ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:10/v1/responses").unwrap(), "fixture").unwrap();
        assert!(restored.check_source(&other).is_err());
    }

    #[test]
    fn native_request_merges_include_and_rejects_server_state() {
        let mut body = json!({"input":[],"include":["message.output_text.logprobs"]});
        prepare_request(&mut body).unwrap();
        prepare_request(&mut body).unwrap();
        assert_eq!(body["include"], json!(["message.output_text.logprobs","reasoning.encrypted_content"]));
        assert_eq!(body["store"], false);
        assert!(prepare_request(&mut json!({"previous_response_id":"resp-old"})).is_err());
        assert!(prepare_request(&mut json!({"store":true})).is_err());
    }

    #[test]
    fn final_input_cannot_move_native_state_or_change_its_tool_context() {
        let expected = vec![json!({"type":"message","role":"user","content":"original"}), json!({"type":"reasoning","id":"rs"}), json!({"type":"function_call","call_id":"call"}), json!({"type":"function_call_output","call_id":"call","output":"receipt"})];
        assert!(verify_final_input(&json!({"input":expected}), &expected).is_ok());
        assert!(verify_final_input(&json!({"input":[expected[1]]}), &expected).is_err());
        let mut moved = expected.clone();
        moved.swap(0, 1);
        assert!(verify_final_input(&json!({"input":moved}), &expected).is_err());
        let mut changed = expected.clone();
        changed[3]["output"] = json!("different");
        assert!(verify_final_input(&json!({"input":changed}), &expected).is_err());
    }

    #[test]
    fn public_mirror_projects_only_native_blocks_not_tool_input_data() {
        let item = ResponsesReasoningItem::received(&json!({"type":"reasoning","id":"rs-public","summary":[],"encrypted_content":"opaque-public-canary"})).unwrap();
        let ordinary_input = json!({"type":"codeness_responses_reasoning","payload":{"example":"ordinary tool data"}});
        let line = json!({"type":"assistant","message":{"role":"assistant","content":[item.storage_value(),{"type":"tool_use","id":"call","name":"Write","input":ordinary_input}]}}).to_string();
        let public:Value = serde_json::from_slice(&public_jsonl_line(line.as_bytes()).unwrap()).unwrap();
        assert_eq!(public["message"]["content"][1]["input"],ordinary_input);
        assert!(!public.to_string().contains("opaque-public-canary"));
        let user = json!({"role":"user","content":[item.storage_value()]});
        assert!(!public_message_value(&user).to_string().contains("opaque-public-canary"));
    }
}
