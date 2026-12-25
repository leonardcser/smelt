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
mod image_fit;
pub mod kimi_code;
mod kind;
mod openai;
mod pricing;
mod provider;
mod random;
mod response;
pub mod sse;
mod stream;
mod tool;
pub mod usage;

pub use anthropic_models::{parse_claude_model_version, ClaudeModelFamily, ClaudeModelVersion};
pub use cache::{clamp_prompt_cache_key, sort_tools_for_cache_stability, CacheConfig};
pub use client::{
    ChatOptions, ChatProvider, ChatRequest, ChatRequestOptions, ChatTransport, CopilotInitiator,
    PreparedRequest, ProviderClient, RequestAttemptInfo,
};
pub use config::{
    effective_reasoning_effort, merged_input_modalities, reasoning_catalog,
    resolved_input_modalities,
};
pub(crate) use endpoint::endpoint_url;
pub use endpoint::{api_base_normalization_hint, normalize_api_base, ApiBaseNormalizationHint};
pub(crate) use error::{parse_retry_after, retry_delay_for, unix_now};
pub use error::{quota_exceeded_message, ProviderError};
pub use event::{ProviderStreamEvent, ReasoningStreamEvent, ToolCallStreamEvent};
pub(crate) use format::apply_response_format;
pub use format::ResponseFormat;
pub use http::{client as http_client, client_builder as http_client_builder};
pub(crate) use kind::api_key_auth;
pub use kind::{
    is_kimi_code_api_base, AgentKind, ApiKeyAuth, AuthKind, BackendKind, ProviderDescriptor,
    ProviderKind, WireApi,
};
pub use pricing::{
    resolve as resolve_pricing, resolve_rates, ModelPricing, PricingSource, Rates, ResolvedPricing,
};
pub(crate) use protocol::ModelConfig;
pub use provider::Provider;
pub use random::{random_bytes, random_uuid};
pub(crate) use response::{
    non_empty, non_empty_blocks, parse_openai_usage, sanitize_tool_call_arguments, sum_tokens,
    ToolCallDraft,
};
pub use response::{
    tokens_per_sec, ChatResponse, ChatResponseMetadata, CompletedReasoningPart, Ending,
    ParsedResponse,
};
pub use stream::StreamParser;
pub use tokio_util::sync::CancellationToken;
pub use tool::{FunctionSchema, ToolDefinition};
