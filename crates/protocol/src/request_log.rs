//! Persistent log of provider requests/responses for session introspection.
//!
//! Stored by the engine in the per-session SQLite request audit. One entry per
//! logical request attempt, so retries and auxiliary `EngineAsk` calls are all
//! captured. The same shape is used for optional JSONL debug export.

use crate::message::{Message, ToolCall};
use crate::usage::TokenUsage;
use serde::{Deserialize, Serialize};

/// How much of a request audit entry is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestAuditPayloadMode {
    Summary { raw_body_size: Option<u64> },
    Full,
}

impl RequestAuditPayloadMode {
    pub const SUMMARY: Self = Self::Summary {
        raw_body_size: None,
    };
}

/// One provider request attempt, suitable for SQLite audit storage and JSONL export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestLogEntry {
    /// Stable id: `turn_id` for main turns, `ask_id` for auxiliary requests.
    pub request_id: u64,
    /// `"turn"` or `"engine_ask"`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_len: Option<usize>,
    pub timestamp_ms: u64,
    pub provider_kind: String,
    pub api_base: String,
    pub model: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub body: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Message>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<crate::event::ToolDef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<RequestResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// One-based number of this attempt within the logical request.
    pub attempt: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RequestError>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// A provider stop token ID or a stop-sequence match without the sequence text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    TokenId(u64),
    StopSequence,
}

impl StopReason {
    pub fn from_wire(value: &serde_json::Value) -> Option<Self> {
        value.as_u64().map(Self::TokenId).or_else(|| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|_| Self::StopSequence)
        })
    }
}

/// Parsed response summary for the request log. Streaming responses do not
/// retain the raw SSE body, only the final parsed content.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Verbatim non-streaming response body, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
}

/// Provider-facing error captured for the request log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestError {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_reason_does_not_retain_sequence_text() {
        assert_eq!(
            StopReason::from_wire(&json!(248044)),
            Some(StopReason::TokenId(248044))
        );
        let reason = StopReason::from_wire(&json!("sensitive-stop-sequence")).unwrap();
        assert_eq!(
            serde_json::to_value(reason).unwrap(),
            json!("stop_sequence")
        );
        for invalid in [json!(null), json!(""), json!(-1), json!({"token": 1})] {
            assert_eq!(StopReason::from_wire(&invalid), None);
        }
    }

    #[test]
    fn audit_payloads_without_diagnostics_round_trip_unchanged() {
        let response: RequestResponse = serde_json::from_value(json!({"content": "done"})).unwrap();
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"content": "done"})
        );
        let error = json!({"kind": "network", "message": "timeout"});
        let parsed: RequestError = serde_json::from_value(error.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), error);
    }
}
