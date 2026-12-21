#[cfg(test)]
#[path = "../../rust/mcp_claudeai_response.rs"]
mod mcp_claudeai_response;

#[cfg(test)]
#[path = "../../rust/mcp/elicitation_validation.rs"]
mod elicitation_validation;

// The elicitation validator uses the shared JS-compatible serializer only
// when formatting an unsupported-schema error. Keep this leaf harness focused
// on validation and use serde_json for that unrelated error-only boundary.
#[cfg(test)]
mod json {
    pub fn stringify_js(value: &serde_json::Value) -> String {
        serde_json::to_string(value).expect("JSON values are serializable")
    }
}
