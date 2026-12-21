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
        if endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            bail!(
                "Responses reasoning endpoint cannot contain credentials, a query, or a fragment"
            );
        }
        if model.is_empty() || model.chars().any(char::is_whitespace) {
            bail!("Responses reasoning source requires a valid wire model");
        }
        let host = endpoint
            .host_str()
            .context("Responses endpoint has no host")?;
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

    fn is_valid(&self) -> bool {
        self.endpoint_sha256.len() == 64
            && self
                .endpoint_sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && !self.model.is_empty()
            && !self.model.chars().any(char::is_whitespace)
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
        Self {
            item: Value::Null,
            source: None,
        }
    }
    pub fn received(item: &Value) -> Result<Self> {
        let result = Self {
            item: item.clone(),
            source: None,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.item.is_object() || self.item["type"] != "reasoning" {
            bail!("invalid native Responses reasoning item type");
        }
        if self
            .item
            .get("id")
            .is_some_and(|id| !id.as_str().is_some_and(|id| !id.is_empty()))
        {
            bail!("invalid native Responses reasoning item identity");
        }
        if self
            .item
            .get("encrypted_content")
            .is_some_and(|payload| !payload.is_null() && !payload.is_string())
        {
            bail!("invalid native Responses opaque reasoning payload type");
        }
        if let Some(summary) = self.item.get("summary") {
            let parts = summary
                .as_array()
                .context("invalid Responses reasoning summary")?;
            if parts
                .iter()
                .any(|part| part["type"] != "summary_text" || !part["text"].is_string())
            {
                bail!("invalid Responses reasoning summary part");
            }
        }
        if self
            .source
            .as_ref()
            .is_some_and(|source| !source.is_valid())
        {
            bail!("invalid native Responses reasoning source");
        }
        Ok(())
    }

    pub fn id(&self) -> Option<&str> {
        self.item["id"].as_str()
    }

    pub fn merge_snapshot(&mut self, snapshot: &Self) -> Result<()> {
        for (key, value) in snapshot
            .item
            .as_object()
            .context("invalid reasoning snapshot")?
        {
            if self.item.get(key).is_some_and(|previous| previous != value) {
                return Err(protocol_error(
                    "Responses reasoning snapshot conflicts with a completed item",
                ));
            }
            self.item[key] = value.clone();
        }
        self.validate()
    }

    pub fn summary_text(&self) -> String {
        self.item["summary"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect()
    }

    pub fn public_block(&self) -> Value {
        json!({"type":"thinking", "thinking":self.summary_text()})
    }

    pub fn replay_value(&self) -> Result<Value> {
        self.validate_replay_state()?;
        if self.source.is_none() {
            return Err(protocol_error(
                "native Responses reasoning has no verified source; resume on its original route",
            ));
        }
        Ok(self.item.clone())
    }

    fn validate_replay_state(&self) -> Result<()> {
        self.validate()?;
        if self
            .item
            .get("status")
            .is_some_and(|status| status != "completed")
        {
            return Err(protocol_error(
                "Responses reasoning item is not complete; opaque replay cannot be reconstructed",
            ));
        }
        if !self.item["encrypted_content"]
            .as_str()
            .is_some_and(|payload| !payload.is_empty())
        {
            return Err(protocol_error(
                "Responses deployment returned no encrypted reasoning state; lossless stateless replay is unavailable",
            ));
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
            bail!(
                "native Responses reasoning belongs to a different endpoint or model; continue on its original route or start a new conversation"
            );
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

pub fn validate_history(
    messages: &[RichMessage],
    kind: ProviderKind,
    source: Option<&ResponsesReasoningSource>,
) -> Result<Vec<Value>> {
    let mut expected = Vec::new();
    let mut identities = std::collections::BTreeSet::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ResponsesReasoning(item) = block {
                if kind != ProviderKind::OpenAiResponses || message.role != "assistant" {
                    bail!("native Responses reasoning cannot be replayed by this provider or role");
                }
                item.check_source(
                    source.context("native Responses reasoning source is unavailable")?,
                )?;
                if let Some(id) = item.id()
                    && !identities.insert(id)
                {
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
            if let Some(id) = item.id()
                && !identities.insert(id)
            {
                return Err(protocol_error(
                    "duplicate native Responses reasoning identity in provider output",
                ));
            }
            if turn.status == super::TurnStatus::Completed || !turn.tool_calls.is_empty() {
                item.validate_replay_state()?;
            }
        }
    }
    Ok(())
}

pub fn prepare_request(body: &mut Value) -> Result<()> {
    if body.get("previous_response_id").is_some() {
        bail!(
            "previous_response_id cannot be combined with the full-history stateless Responses contract"
        );
    }
    if body
        .get("store")
        .is_some_and(|store| store != &Value::Bool(false))
    {
        bail!(
            "stateless Responses requires store:false; remove the conflicting extra-body override"
        );
    }
    body["store"] = Value::Bool(false);
    let mut include = match body.get("include") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .filter(|values| values.iter().all(Value::is_string))
            .context("Responses include must be an array of strings")?
            .clone(),
    };
    if !include
        .iter()
        .any(|value| value == "reasoning.encrypted_content")
    {
        include.push(json!("reasoning.encrypted_content"));
    }
    body["include"] = Value::Array(include);
    Ok(())
}

pub fn verify_final_input(body: &Value, expected: &[Value]) -> Result<()> {
    let items = body["input"]
        .as_array()
        .context("Responses input must be a history array")?;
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
    }
    if value.get("content").is_some() {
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
    use reqwest::Url;

    fn fixture_source() -> ResponsesReasoningSource {
        ResponsesReasoningSource::new(
            &Url::parse("https://responses.example.invalid/v1").expect("fixture URL"),
            "gpt-synthetic-responses",
        )
        .expect("synthetic Responses source")
    }

    fn fixture_item_with_id(id: &str, encrypted_content: &str) -> ResponsesReasoningItem {
        let mut item = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": id,
            "status": "completed",
            "encrypted_content": encrypted_content,
            "summary": [{"type": "summary_text", "text": "synthetic summary"}],
        }))
        .expect("synthetic Responses reasoning item");
        let source = fixture_source();
        item.bind_received(&source)
            .expect("bind synthetic Responses source");
        item
    }

    fn fixture_item() -> ResponsesReasoningItem {
        fixture_item_with_id("rs_synthetic_001", "opaque-encrypted-reasoning-fixture")
    }

    #[test]
    fn storage_roundtrip_preserves_opaque_item_and_verified_source() {
        let item = fixture_item();
        let storage = item.storage_value();
        let restored = ResponsesReasoningItem::from_storage(&storage)
            .expect("stored Responses reasoning should decode");

        assert_eq!(restored, item);
        assert_eq!(
            restored.replay_value().expect("stored item should replay"),
            json!({
                "type": "reasoning",
                "id": "rs_synthetic_001",
                "status": "completed",
                "encrypted_content": "opaque-encrypted-reasoning-fixture",
                "summary": [{"type": "summary_text", "text": "synthetic summary"}],
            })
        );
        restored
            .check_source(&fixture_source())
            .expect("matching source should remain verified");
        assert_eq!(
            storage["payload"]["item"]["encrypted_content"],
            "opaque-encrypted-reasoning-fixture"
        );
        assert_eq!(
            storage["payload"]["source"]["model"],
            "gpt-synthetic-responses"
        );

        let mut tampered_source = storage.clone();
        tampered_source["payload"]["source"] = json!({"endpoint_sha256": "", "model": ""});
        assert!(ResponsesReasoningItem::from_storage(&tampered_source).is_err());

        let unbound = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": "rs_unbound",
            "status": "completed",
            "encrypted_content": "opaque-unbound",
        }))
        .expect("unbound received item");
        assert!(unbound.replay_value().is_err());

        let mut incomplete = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": "rs_incomplete",
            "status": "in_progress",
            "encrypted_content": "opaque-incomplete",
        }))
        .expect("incomplete received item");
        incomplete
            .bind_received(&fixture_source())
            .expect("bind incomplete item");
        assert!(incomplete.replay_value().is_err());
    }

    #[test]
    fn matching_responses_replay_succeeds_and_incompatible_provider_or_source_fails_closed() {
        let item = fixture_item();
        let history = vec![RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                ContentBlock::ResponsesReasoning(item.clone()),
                ContentBlock::Text("synthetic answer".to_owned()),
            ],
            is_meta: None,
        }];

        let expected = validate_history(
            &history,
            ProviderKind::OpenAiResponses,
            Some(&fixture_source()),
        )
        .expect("matching OpenAI Responses history should replay");
        assert_eq!(
            expected,
            vec![item.replay_value().expect("fixture item should replay")]
        );

        assert!(
            validate_history(&history, ProviderKind::OpenAiChat, Some(&fixture_source())).is_err()
        );
        assert!(
            validate_history(&history, ProviderKind::Anthropic, Some(&fixture_source())).is_err()
        );
        assert!(validate_history(&history, ProviderKind::OpenAiResponses, None).is_err());

        let incompatible_endpoint = ResponsesReasoningSource::new(
            &Url::parse("https://other-responses.example.invalid/v1").expect("fixture URL"),
            "gpt-synthetic-responses",
        )
        .expect("incompatible synthetic endpoint source");
        assert!(
            validate_history(
                &history,
                ProviderKind::OpenAiResponses,
                Some(&incompatible_endpoint),
            )
            .is_err()
        );

        let incompatible_model = ResponsesReasoningSource::new(
            &Url::parse("https://responses.example.invalid/v1").expect("fixture URL"),
            "gpt-other-model",
        )
        .expect("incompatible synthetic model source");
        assert!(
            validate_history(
                &history,
                ProviderKind::OpenAiResponses,
                Some(&incompatible_model),
            )
            .is_err()
        );

        let wrong_role = vec![RichMessage {
            role: "user".to_owned(),
            content: vec![ContentBlock::ResponsesReasoning(item.clone())],
            is_meta: None,
        }];
        assert!(
            validate_history(
                &wrong_role,
                ProviderKind::OpenAiResponses,
                Some(&fixture_source()),
            )
            .is_err()
        );

        let duplicate_id = vec![RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                ContentBlock::ResponsesReasoning(item.clone()),
                ContentBlock::ResponsesReasoning(item),
            ],
            is_meta: None,
        }];
        assert!(
            validate_history(
                &duplicate_id,
                ProviderKind::OpenAiResponses,
                Some(&fixture_source()),
            )
            .is_err()
        );

        let unusable_history = vec![RichMessage {
            role: "assistant".to_owned(),
            content: vec![ContentBlock::ResponsesReasoning(
                ResponsesReasoningItem::unusable(),
            )],
            is_meta: None,
        }];
        assert!(
            validate_history(
                &unusable_history,
                ProviderKind::OpenAiResponses,
                Some(&fixture_source()),
            )
            .is_err()
        );
    }

    #[test]
    fn public_jsonl_projection_omits_opaque_encrypted_payload() {
        let item = fixture_item();
        let line = json!({
            "message": {
                "role": "assistant",
                "content": [item.storage_value(), {"type": "text", "text": "synthetic answer"}],
            }
        });
        let projected_bytes = public_jsonl_line(
            serde_json::to_string(&line)
                .expect("synthetic mirror line")
                .as_bytes(),
        )
        .expect("public JSONL projection");
        assert!(projected_bytes.ends_with(b"\n"));
        let projected: Value = serde_json::from_slice(&projected_bytes).expect("projected JSONL");
        let serialized = projected.to_string();

        assert_eq!(
            projected["message"]["content"][0],
            json!({"type": "thinking", "thinking": "synthetic summary"})
        );
        assert!(
            projected["message"]["content"][0]
                .get("encrypted_content")
                .is_none()
        );
        assert!(!serialized.contains("opaque-encrypted-reasoning-fixture"));
        assert!(!serialized.contains("codeness_responses_reasoning"));
        assert!(!serialized.contains("endpoint_sha256"));
        assert!(!serialized.contains("gpt-synthetic-responses"));
        assert!(!serialized.contains("rs_synthetic_001"));
        assert_eq!(
            item.storage_value()["payload"]["item"]["encrypted_content"],
            "opaque-encrypted-reasoning-fixture"
        );
    }

    #[test]
    fn public_redaction_covers_invalid_payload_wrong_role_dual_fields_and_debug() {
        let item = fixture_item();
        let source = fixture_source();

        let item_debug = format!("{item:?}");
        assert!(!item_debug.contains("opaque-encrypted-reasoning-fixture"));
        assert!(!item_debug.contains("rs_synthetic_001"));
        assert!(!item_debug.contains("synthetic summary"));

        let source_debug = format!("{source:?}");
        assert!(!source_debug.contains("gpt-synthetic-responses"));
        assert!(!source_debug.contains("responses.example.invalid"));

        let corrupted_assistant = json!({
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "codeness_responses_reasoning",
                    "payload": {"item": {"encrypted_content": "opaque-corrupted-secret"}},
                }],
            }
        });
        let corrupted_projected: Value = serde_json::from_slice(
            &public_jsonl_line(corrupted_assistant.to_string().as_bytes())
                .expect("corrupted assistant projection"),
        )
        .expect("corrupted projected JSON");
        assert_eq!(
            corrupted_projected["message"]["content"][0],
            json!({
                "type": "thinking",
                "thinking": "[invalid native reasoning metadata omitted]"
            })
        );
        assert!(
            !corrupted_projected
                .to_string()
                .contains("opaque-corrupted-secret")
        );

        let wrong_role = json!({
            "message": {
                "role": "user",
                "content": [item.storage_value()],
            }
        });
        let wrong_role_projected: Value = serde_json::from_slice(
            &public_jsonl_line(wrong_role.to_string().as_bytes()).expect("wrong-role projection"),
        )
        .expect("wrong-role projected JSON");
        assert_eq!(
            wrong_role_projected["message"]["content"][0],
            json!({
                "type": "text",
                "text": "[native reasoning metadata omitted for invalid role]"
            })
        );
        assert!(
            !wrong_role_projected
                .to_string()
                .contains("opaque-encrypted-reasoning-fixture")
        );
        assert!(
            !wrong_role_projected
                .to_string()
                .contains("synthetic summary")
        );

        let dual_field = json!({
            "role": "assistant",
            "content": [fixture_item_with_id("rs_top", "opaque-top-secret").storage_value()],
            "message": {
                "role": "assistant",
                "content": [fixture_item_with_id("rs_nested", "opaque-nested-secret").storage_value()],
            }
        });
        let dual_projected: Value = serde_json::from_slice(
            &public_jsonl_line(dual_field.to_string().as_bytes()).expect("dual-field projection"),
        )
        .expect("dual-field projected JSON");
        let dual_text = dual_projected.to_string();
        assert!(!dual_text.contains("opaque-top-secret"));
        assert!(!dual_text.contains("opaque-nested-secret"));
        assert!(!dual_text.contains("codeness_responses_reasoning"));

        let invalid_json_err =
            public_jsonl_line(b"{not-json opaque-unparsed-secret").expect_err("invalid JSON fails");
        assert!(
            !invalid_json_err
                .to_string()
                .contains("opaque-unparsed-secret")
        );
    }
}
