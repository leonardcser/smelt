//! Everything smelt needs to talk to models.
//!
//! This crate owns API request/response shaping, streaming parsers, provider
//! error classification, provider-specific protocol helpers, OAuth accounts
//! for managed providers ([`auth`]), and the configured
//! [`Provider`] that ties them together into authenticated chat
//! requests. It does not own transcript state, UI policy, agent backends, or
//! tool execution.

mod anthropic;
mod anthropic_models;
pub mod auth;
mod cache;
pub mod catalog;
mod chat_completions;
mod client;
pub mod codex;
mod config;
pub mod copilot;
mod endpoint;
mod error;
mod event;
mod extract;
mod format;
mod http;
pub mod kimi_code;
mod kind;
mod openai;
mod pricing;
mod provider;
mod random;
mod response;
mod sse;
mod stream;
mod tool;
pub mod usage;

pub use anthropic_models::{parse_claude_model_version, ClaudeModelFamily, ClaudeModelVersion};
pub use cache::{clamp_prompt_cache_key, sort_tools_for_cache_stability, CacheConfig};
#[cfg(feature = "test-support")]
pub use client::{context_window_from_models_entry, emit_retry, models_entry_matches};
pub use client::{
    ChatOptions, ChatProvider, ChatRequest, ChatRequestOptions, ChatTransport, CopilotInitiator,
    PreparedRequest, ProviderClient, RequestAttemptInfo,
};
pub use config::{effective_reasoning_effort, reasoning_catalog, resolved_input_modalities};
#[cfg(not(feature = "test-support"))]
pub(crate) use endpoint::endpoint_url;
#[cfg(feature = "test-support")]
pub use endpoint::endpoint_url;
pub use endpoint::{api_base_normalization_hint, normalize_api_base, ApiBaseNormalizationHint};
#[cfg(feature = "test-support")]
pub use error::{
    backoff_delay, format_epoch_local, format_rate_limit, json_as_u64, parse_resets_at,
    parse_retry_after, parse_retry_from_body, rate_limit_error, retry_delay_for, unix_secs,
};
#[cfg(not(feature = "test-support"))]
pub(crate) use error::{parse_retry_after, retry_delay_for};
pub use error::{quota_exceeded_message, unix_now, ProviderError};
pub use event::{ProviderStreamEvent, ReasoningStreamEvent, ToolCallStreamEvent};
#[cfg(not(feature = "test-support"))]
pub(crate) use format::apply_response_format;
pub use format::ResponseFormat;
#[cfg(feature = "test-support")]
pub use format::{anthropic_supports_structured_output, apply_response_format};
pub use http::{client as http_client, client_builder as http_client_builder};
#[cfg(not(feature = "test-support"))]
pub(crate) use kind::api_key_auth;
#[cfg(feature = "test-support")]
pub use kind::api_key_auth;
pub use kind::{
    is_kimi_code_api_base, AgentKind, ApiKeyAuth, AuthKind, BackendKind, ProviderDescriptor,
    ProviderKind, WireApi,
};
pub use pricing::{resolve as resolve_pricing, ModelPricing, PricingSource, ResolvedPricing};
pub(crate) use protocol::ModelConfig;
pub use provider::Provider;
pub use random::{random_bytes, random_uuid};
#[cfg(not(feature = "test-support"))]
pub(crate) use response::{
    collect_indexed_tool_calls, non_empty, non_empty_blocks, sanitize_tool_call_arguments,
};
#[cfg(feature = "test-support")]
pub use response::{
    collect_indexed_tool_calls, non_empty, non_empty_blocks, sanitize_tool_call_arguments,
};
pub use response::{
    ChatResponse, ChatResponseMetadata, CompletedReasoningPart, Ending, ParsedResponse,
};
pub use stream::StreamParser;
pub use tokio_util::sync::CancellationToken;
pub use tool::{FunctionSchema, ToolDefinition};
