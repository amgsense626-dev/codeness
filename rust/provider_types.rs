//! Shared provider and API format types.
//!
//! This module breaks the api ↔ config circular dependency by extracting
//! the types both modules need into a shared location.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// API format for provider requests.
///
/// Determines the request/response format and authentication scheme.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    /// Anthropic Messages API (default)
    #[default]
    Anthropic,
    /// `OpenAI` Chat Completions API
    Openai,
    /// OpenAI-compatible with response format extensions
    #[serde(rename = "openai_responses")]
    #[value(name = "openai-responses")]
    OpenaiResponses,
}

/// Wire family the transport dispatches on. [`ApiFormat`] only exposes the three
/// formats the CLI currently accepts, so `Gemini`, `Bedrock` and `Vertex` are
/// reachable through `adapter_for` until the config layer exposes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
    Bedrock,
    Vertex,
}

impl ProviderKind {
    #[must_use]
    pub fn from_format(format: ApiFormat) -> Self {
        match format {
            ApiFormat::Anthropic => Self::Anthropic,
            ApiFormat::Openai => Self::OpenAiChat,
            ApiFormat::OpenaiResponses => Self::OpenAiResponses,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai",
            Self::OpenAiResponses => "openai_responses",
            Self::Gemini => "gemini",
            Self::Bedrock => "bedrock",
            Self::Vertex => "vertex",
        }
    }

    /// Resolve a configured provider name. This lets the config layer expose
    /// Gemini/Bedrock/Vertex without this module having to know its enum.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::OpenAiChat),
            "openai-responses" | "openai_responses" => Some(Self::OpenAiResponses),
            "gemini" => Some(Self::Gemini),
            "bedrock" => Some(Self::Bedrock),
            "vertex" => Some(Self::Vertex),
            _ => None,
        }
    }

    /// Anthropic Messages wire format: the direct API, Bedrock and Vertex all
    /// encode and decode the same message/block shapes.
    #[must_use]
    pub fn is_anthropic_messages(self) -> bool {
        matches!(self, Self::Anthropic | Self::Bedrock | Self::Vertex)
    }

    /// Legacy injects the client-generated `x-client-request-id` only where the
    /// endpoint is known to log it: Bedrock and Vertex reject unknown headers.
    #[must_use]
    pub fn accepts_client_request_id(self) -> bool {
        !matches!(self, Self::Bedrock | Self::Vertex)
    }
}
