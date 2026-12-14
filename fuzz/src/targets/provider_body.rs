//! Provider request bodies, built by the client's own request preparation.
//!
//! Each input is one conversation with tools and request options, sent to an
//! Anthropic Messages, an OpenAI Responses and a Chat Completions provider
//! (the provider of each wire chosen by the input). Every body must be
//! well-formed for its wire: tool calls answered by results, no blank text
//! blocks or internal fields, reasoning replayed only where it was produced,
//! every tool definition, text and image carried over, and the
//! request options in the right place.
//!
//! Each input also applies one change that must keep the provider's prompt
//! cache: appending a turn, a round of tool calls, or changing reasoning
//! effort. The cached prefix (system prompt, tools, earlier messages and the
//! cache routing key) must stay byte-identical, ignoring the moving
//! `cache_control` marker.

use crate::arb;
use crate::history::{self, Answer, History, Origins, Round, Tool, UserInput};
use arbitrary::{Arbitrary, Unstructured};
use protocol::{Content, ContentPart, Message, ModelConfig, ReasoningEffort, Role};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smelt_llm::copilot::{CopilotModel, CopilotTokens};
use smelt_llm::{
    normalize_api_base, BackendKind, CacheConfig, ChatProvider, ChatRequest, CopilotInitiator,
    PreparedRequest, ProviderKind, ResponseFormat, ToolDefinition, WireApi,
};
use std::collections::BTreeSet;

const MODELS: &[&str] = &[
    "claude-sonnet-4-6",
    "claude-opus-4-5",
    "claude-3-5-haiku-latest",
    "gpt-5.1-codex",
    "gpt-4o",
    "kimi-k2",
    "mythos-1",
];
const PROVIDER_TYPES: &[&str] = &[
    "anthropic",
    "anthropic-compatible",
    "openai",
    "openai-compatible",
    "codex",
    "copilot",
    "kimi-code",
    "claude-code",
];
const SCHEMA_NAME: &str = "fuzz_schema";

fn text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    arb::text(u, 8)
}

fn opt_text(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    Ok(if u.arbitrary()? { Some(text(u)?) } else { None })
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum AnthropicProvider {
    Anthropic,
    AnthropicCompatible,
    KimiCode,
    Copilot,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum ResponsesProvider {
    OpenAi,
    Codex,
    Copilot,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum ChatCompletionsProvider {
    OpenAiCompatible,
    Copilot,
}

/// A name from a palette of meaningful values, or any text.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum Name {
    Known(u8),
    Custom(#[arbitrary(with = text)] String),
}

impl Name {
    fn resolve(&self, palette: &[&str]) -> String {
        match self {
            Name::Known(index) => palette[usize::from(*index) % palette.len()].into(),
            Name::Custom(name) => name.clone(),
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Config {
    temperature: Option<u8>,
    max_tokens: Option<u16>,
    thinking_token_budget: Option<u16>,
    supports_reasoning: Option<bool>,
    supports_fast_mode: Option<bool>,
    /// 0: unknown, 1: text, 2: text and images, 3: text, images and PDFs.
    input_modalities: u8,
}

impl Config {
    fn build(&self) -> ModelConfig {
        let modalities: &[&str] = match self.input_modalities % 4 {
            0 => &[],
            1 => &["text"],
            2 => &["text", "image"],
            _ => &["text", "image", "pdf"],
        };
        ModelConfig {
            temperature: self.temperature.map(|t| f64::from(t) / 100.0),
            max_tokens: self.max_tokens.map(u32::from),
            thinking_token_budget: self.thinking_token_budget.map(u32::from),
            supports_reasoning: self.supports_reasoning,
            supports_fast_mode: self.supports_fast_mode,
            input_modalities: (!modalities.is_empty())
                .then(|| modalities.iter().map(|m| m.to_string()).collect()),
            ..ModelConfig::default()
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Cache {
    anthropic_markers: bool,
    ttl_long: bool,
    #[arbitrary(with = opt_text)]
    prompt_cache_key: Option<String>,
}

/// One change to a conversation that must keep its cached prefix.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum StableAction {
    /// The model answers and the user sends the next input.
    AppendTurn { answer: Answer, next: UserInput },
    /// The model calls tools and their results come back.
    AppendRound(Round),
    /// The user picks another reasoning effort.
    ChangeEffort(u8),
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    history: History,
    tools: Vec<Tool>,
    model: Name,
    effort: u8,
    config: Config,
    cache: Cache,
    response_format: bool,
    fast_mode: bool,
    stream: bool,
    #[arbitrary(with = text)]
    api_base: String,
    anthropic: AnthropicProvider,
    responses: ResponsesProvider,
    chat: ChatCompletionsProvider,
    action: StableAction,
    /// Configured provider type, for the endpoint routing checks.
    provider_type: Name,
}

fn effort(index: u8) -> ReasoningEffort {
    let known = ReasoningEffort::KNOWN;
    known[usize::from(index) % known.len()].clone()
}

/// The provider side of one request: its kind and, for Copilot, the
/// credentials and model metadata that pick the wire.
struct Endpoint {
    kind: ProviderKind,
    copilot: Option<(CopilotTokens, CopilotModel)>,
}

impl Endpoint {
    fn new(kind: ProviderKind, api_base: &str, copilot_wire: WireApi) -> Self {
        let copilot = (kind == ProviderKind::Copilot).then(|| {
            let (id, vendor) = match copilot_wire {
                WireApi::AnthropicMessages => ("claude-sonnet-4", Some("Anthropic".to_string())),
                WireApi::OpenAiResponses => ("gpt-5", None),
                WireApi::ChatCompletions => ("gpt-4o", None),
            };
            let tokens = CopilotTokens {
                refresh_token: "refresh".into(),
                access_token: "access".into(),
                expires_at: u64::MAX,
                api_base: api_base.to_string(),
                last_refresh: 0,
            };
            let model = CopilotModel {
                id: id.into(),
                name: id.into(),
                vendor,
                family: None,
                capability_type: None,
                context_window: None,
                max_output_tokens: None,
                policy_state: None,
                supported_reasoning_efforts: Vec::new(),
            };
            (tokens, model)
        });
        Self { kind, copilot }
    }

    fn provider<'a>(&'a self, model: &str, has_images: bool) -> ChatProvider<'a> {
        match &self.copilot {
            Some((tokens, metadata)) => ChatProvider::copilot(
                tokens,
                model,
                Some(metadata),
                CopilotInitiator::User,
                has_images,
            ),
            None => ChatProvider::none(self.kind),
        }
    }
}

/// Everything of a request except its messages and effort.
struct Options<'a> {
    input: &'a Input,
    model: String,
    tools: Vec<ToolDefinition>,
    config: ModelConfig,
    cache: CacheConfig,
}

impl Options<'_> {
    fn prepare(
        &self,
        endpoint: &Endpoint,
        api_base: &str,
        model: &str,
        messages: &[Message],
        effort: ReasoningEffort,
    ) -> PreparedRequest {
        let has_images = messages.iter().any(has_images);
        let request = ChatRequest {
            provider: endpoint.provider(model, has_images),
            api_base,
            model,
            messages,
            tools: &self.tools,
            effort,
            config: &self.config,
            cache: self.cache.clone(),
            response_format: self.input.response_format.then(|| ResponseFormat {
                name: SCHEMA_NAME.into(),
                schema: json!({"type": "object", "properties": {"answer": {"type": "string"}}}),
            }),
            fast_mode: self.input.fast_mode,
        };
        request
            .prepare(self.input.stream)
            .expect("every endpoint has credentials")
    }

    /// The origin a Chat Completions reply records for this endpoint.
    fn origin(&self, endpoint: &Endpoint, api_base: &str, model: &str) -> Value {
        self.prepare(endpoint, api_base, model, &[], ReasoningEffort::Off)
            .reasoning_origin
            .unwrap_or(Value::Null)
    }
}

fn has_images(message: &Message) -> bool {
    matches!(&message.content, Some(Content::Parts(parts))
        if parts.iter().any(|part| matches!(part, ContentPart::ImageUrl { .. })))
}

pub fn run(input: Input) {
    check_routing(&input);

    let options = Options {
        input: &input,
        model: input.model.resolve(MODELS),
        tools: history::tools(&input.tools),
        config: input.config.build(),
        cache: CacheConfig {
            anthropic_markers: input.cache.anthropic_markers,
            ttl_long: input.cache.ttl_long,
            prompt_cache_key: input.cache.prompt_cache_key.clone(),
        },
    };
    let api_base = input.api_base.as_str();
    let model = options.model.as_str();
    let endpoints = [
        Endpoint::new(
            match input.anthropic {
                AnthropicProvider::Anthropic => ProviderKind::Anthropic,
                AnthropicProvider::AnthropicCompatible => ProviderKind::AnthropicCompatible,
                AnthropicProvider::KimiCode => ProviderKind::KimiCode,
                AnthropicProvider::Copilot => ProviderKind::Copilot,
            },
            api_base,
            WireApi::AnthropicMessages,
        ),
        Endpoint::new(
            match input.responses {
                ResponsesProvider::OpenAi => ProviderKind::OpenAi,
                ResponsesProvider::Codex => ProviderKind::Codex,
                ResponsesProvider::Copilot => ProviderKind::Copilot,
            },
            api_base,
            WireApi::OpenAiResponses,
        ),
        Endpoint::new(
            match input.chat {
                ChatCompletionsProvider::OpenAiCompatible => ProviderKind::OpenAiCompatible,
                ChatCompletionsProvider::Copilot => ProviderKind::Copilot,
            },
            api_base,
            WireApi::ChatCompletions,
        ),
    ];
    let chat = &endpoints[2];
    let other_provider = Endpoint::new(
        if chat.kind == ProviderKind::Copilot {
            ProviderKind::OpenAiCompatible
        } else {
            ProviderKind::Copilot
        },
        api_base,
        WireApi::ChatCompletions,
    );
    let origins = Origins {
        same: options.origin(chat, api_base, model),
        other_provider: options.origin(&other_provider, api_base, model),
        other_endpoint: options.origin(chat, &format!("{api_base}/other"), model),
        other_model: options.origin(chat, api_base, &format!("{model}-other")),
    };
    let messages = input.history.messages(&origins);
    let (after_messages, after_effort) = match &input.action {
        StableAction::AppendTurn { answer, next } => {
            let mut after = messages.clone();
            after.push(answer.message(&origins));
            after.push(next.message());
            (after, effort(input.effort))
        }
        StableAction::AppendRound(round) => {
            let mut after = messages.clone();
            after.extend(round.messages("call_next", &origins));
            (after, effort(input.effort))
        }
        StableAction::ChangeEffort(other) => (messages.clone(), effort(*other)),
    };

    for endpoint in &endpoints {
        let before = options.prepare(endpoint, api_base, model, &messages, effort(input.effort));
        let expected = Expected {
            options: &options,
            endpoint,
            messages: &messages,
            effort: effort(input.effort),
            origin: &origins.same,
        };
        expected.check(&before);
        let after = options.prepare(
            endpoint,
            api_base,
            model,
            &after_messages,
            after_effort.clone(),
        );
        assert_eq!(
            before.wire_api, after.wire_api,
            "wire changed between requests"
        );
        assert_prefix_stable(before.wire_api, &before.body, &after.body);
    }
}

/// API base normalization is idempotent and never changes which backend a
/// configuration reaches.
fn check_routing(input: &Input) {
    let provider_type = input.provider_type.resolve(PROVIDER_TYPES);
    let normalized = normalize_api_base(&input.api_base);
    assert_eq!(
        normalize_api_base(&normalized),
        normalized,
        "API base normalization is not idempotent"
    );
    assert_eq!(
        BackendKind::from_config_and_url(&provider_type, &input.api_base),
        BackendKind::from_config_and_url(&provider_type, &normalized),
        "API base normalization changed provider routing"
    );
}

struct Expected<'a> {
    options: &'a Options<'a>,
    endpoint: &'a Endpoint,
    messages: &'a [Message],
    effort: ReasoningEffort,
    origin: &'a Value,
}

impl Expected<'_> {
    fn check(&self, request: &PreparedRequest) {
        let body = &request.body;
        let input = self.options.input;
        let kind = self.endpoint.kind;
        assert_eq!(body["model"], self.options.model.as_str(), "model changed");
        assert_no_internal_fields(body);
        let strings = strings(body);
        self.check_carried_over(&strings, request.wire_api);
        self.check_options(request);

        match request.wire_api {
            WireApi::AnthropicMessages => self.check_anthropic(body),
            WireApi::OpenAiResponses => self.check_responses(body),
            WireApi::ChatCompletions => self.check_chat(body),
        }

        let codex = kind == ProviderKind::Codex;
        assert_eq!(request.stream, input.stream || codex, "stream choice");
        assert_eq!(body.get("stream") == Some(&json!(true)), request.stream);
        assert_eq!(
            body.get("stream_options").is_some(),
            request.stream && kind == ProviderKind::OpenAiCompatible,
            "stream_options belongs to streamed OpenAI-compatible requests: {body}"
        );
        let cache_key = input
            .cache
            .prompt_cache_key
            .as_deref()
            .filter(|_| matches!(kind, ProviderKind::OpenAi | ProviderKind::Codex));
        match cache_key {
            Some(key) => {
                let sent = body["prompt_cache_key"]
                    .as_str()
                    .expect("prompt_cache_key is a string");
                assert!(
                    key.starts_with(sent),
                    "prompt_cache_key is not a key prefix"
                );
                assert_eq!(sent.chars().count(), key.chars().count().min(64));
                assert_eq!(request.prompt_cache_key.as_deref(), Some(sent));
            }
            None => assert!(
                body.get("prompt_cache_key").is_none() && request.prompt_cache_key.is_none(),
                "{kind:?} body has a prompt_cache_key"
            ),
        }
        let fast = codex && input.fast_mode && self.options.config.supports_fast_mode == Some(true);
        assert_eq!(
            body.get("service_tier").is_some(),
            fast,
            "service_tier must follow fast mode on supporting Codex models"
        );
        assert_eq!(request.service_tier.is_some(), fast);
    }

    /// Every tool, user text and image, and tool output reaches the body.
    fn check_carried_over(&self, strings: &BTreeSet<&str>, wire: WireApi) {
        let model_takes_images = self
            .options
            .config
            .input_modalities
            .iter()
            .flatten()
            .any(|m| m == "image");
        for message in self.messages {
            match (&message.role, &message.content) {
                (Role::User, Some(Content::Text(text))) if !text.trim().is_empty() => {
                    assert!(strings.contains(text.as_str()), "user text {text:?} lost");
                }
                (Role::User, Some(Content::Parts(parts))) => {
                    for part in parts {
                        match part {
                            ContentPart::Text { text } => {
                                if !text.trim().is_empty() {
                                    assert!(
                                        strings.contains(text.as_str()),
                                        "user text {text:?} lost"
                                    );
                                }
                            }
                            ContentPart::ImageUrl { url, .. } => {
                                let data =
                                    url.split_once(";base64,").map_or(url.as_str(), |(_, d)| d);
                                assert!(
                                    strings.iter().any(|s| s.contains(data)),
                                    "user image {url} lost on {wire:?}"
                                );
                            }
                        }
                    }
                }
                (Role::Tool, content) => {
                    let text = content.as_ref().map(Content::as_text).unwrap_or_default();
                    if !text.trim().is_empty() {
                        assert!(
                            strings.iter().any(|s| s.starts_with(text)),
                            "tool output {text:?} lost on {wire:?}"
                        );
                    }
                    for attachment in &message.attachments {
                        let data = attachment.base64_data();
                        let sent = strings.iter().any(|s| s.contains(data));
                        let modality = attachment.modality().as_str();
                        let noted = strings
                            .iter()
                            .any(|s| s.contains(&format!("[{modality} attachment omitted")));
                        assert!(
                            sent || noted,
                            "attachment neither sent nor noted on {wire:?}"
                        );
                        if attachment.is_supported_tool_result()
                            && modality == "image"
                            && model_takes_images
                        {
                            assert!(sent, "supported tool image left out on {wire:?}");
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn check_options(&self, request: &PreparedRequest) {
        let body = &request.body;
        let input = self.options.input;
        let format = match request.wire_api {
            WireApi::ChatCompletions => body.pointer("/response_format/json_schema/name"),
            WireApi::OpenAiResponses => body.pointer("/text/format/name"),
            WireApi::AnthropicMessages => body.pointer("/output_config/format/type"),
        };
        if request.wire_api == WireApi::AnthropicMessages {
            assert!(
                input.response_format || format.is_none(),
                "unrequested response format"
            );
        } else {
            assert_eq!(
                format.and_then(Value::as_str),
                input.response_format.then_some(SCHEMA_NAME),
                "response format misplaced on {:?}",
                request.wire_api
            );
        }
        let tools = &self.options.tools;
        let sent = body.get("tools").and_then(Value::as_array);
        if tools.is_empty() {
            assert!(sent.is_none(), "empty tools array sent");
            return;
        }
        let sent = sent.expect("tools are sent");
        assert_eq!(sent.len(), tools.len(), "tool count changed");
        for (tool, sent) in tools.iter().zip(sent) {
            let (name, description, parameters) = match request.wire_api {
                WireApi::AnthropicMessages => {
                    (&sent["name"], &sent["description"], &sent["input_schema"])
                }
                WireApi::OpenAiResponses => {
                    (&sent["name"], &sent["description"], &sent["parameters"])
                }
                WireApi::ChatCompletions => (
                    &sent["function"]["name"],
                    &sent["function"]["description"],
                    &sent["function"]["parameters"],
                ),
            };
            assert_eq!(
                name,
                tool.function.name.as_str(),
                "tools reordered or renamed"
            );
            assert_eq!(description, tool.function.description.as_str());
            assert_eq!(parameters, &tool.function.parameters);
        }
    }

    fn check_anthropic(&self, body: &Value) {
        let markers = count_key(body, "cache_control");
        let limit = if self.options.cache.anthropic_markers {
            4
        } else {
            0
        };
        assert!(markers <= limit, "{markers} cache_control markers: {body}");
        assert_no_blank_text_blocks(body);
        let messages = body["messages"].as_array().expect("messages array");
        for (index, message) in messages.iter().enumerate() {
            let role = message["role"].as_str();
            assert!(matches!(role, Some("user" | "assistant")), "role {role:?}");
            let blocks = message["content"].as_array().expect("content array");
            assert!(!blocks.is_empty(), "empty message content");
            let mut seen_answer = false;
            for block in blocks {
                match block["type"].as_str() {
                    Some("thinking" | "redacted_thinking") => assert!(
                        !seen_answer,
                        "thinking after text or tool use in one message: {message}"
                    ),
                    Some("tool_use") => {
                        seen_answer = true;
                        assert!(
                            block["input"].is_object(),
                            "tool_use input is not an object"
                        );
                    }
                    _ => seen_answer = true,
                }
            }
            if role == Some("assistant") {
                let uses = block_ids(message, "tool_use", "id");
                let mut results: Vec<String> = messages[index + 1..]
                    .iter()
                    .take_while(|next| next["role"] == "user")
                    .flat_map(|next| block_ids(next, "tool_result", "tool_use_id"))
                    .collect();
                results.truncate(uses.len());
                assert_eq!(
                    uses, results,
                    "tool_use blocks not answered in order: {body}"
                );
            }
        }
        let replayed = count_where(body, |v| {
            matches!(v["type"].as_str(), Some("thinking" | "redacted_thinking"))
        });
        assert_eq!(
            replayed,
            self.reasoning_blocks(protocol::ReasoningBlock::ANTHROPIC),
            "Anthropic thinking replay count"
        );
        assert_eq!(
            body.get("thinking").is_some(),
            self.effort != ReasoningEffort::Off,
            "thinking must follow reasoning effort"
        );
    }

    fn check_responses(&self, body: &Value) {
        let system: Vec<&str> = self
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_ref().map(Content::as_text).unwrap_or_default())
            .collect();
        let instructions = body["instructions"].as_str().expect("instructions");
        let mut rest = instructions;
        for text in system.iter().filter(|text| !text.is_empty()) {
            let at = rest
                .find(text)
                .unwrap_or_else(|| panic!("system text {text:?} missing from instructions"));
            rest = &rest[at + text.len()..];
        }
        assert_eq!(
            instructions.is_empty(),
            system.iter().all(|text| text.is_empty()),
            "instructions without system text"
        );
        let items = body["input"].as_array().expect("input array");
        let mut pending: Vec<&str> = Vec::new();
        for item in items {
            match item["type"].as_str() {
                Some("function_call") => {
                    let args = item["arguments"].as_str().expect("arguments string");
                    assert!(
                        serde_json::from_str::<Value>(args).is_ok(),
                        "function_call arguments are not JSON: {args}"
                    );
                    pending.push(item["call_id"].as_str().expect("call_id"));
                }
                Some("function_call_output") => {
                    let id = item["call_id"].as_str().expect("call_id");
                    assert_eq!(pending.first(), Some(&id), "output out of order: {body}");
                    pending.remove(0);
                }
                Some("reasoning") => {
                    assert!(item.get("id").is_none(), "reasoning item id replayed")
                }
                _ => assert!(
                    pending.is_empty(),
                    "message between call and output: {body}"
                ),
            }
        }
        let replayed = items
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count();
        assert_eq!(
            replayed,
            self.reasoning_blocks(protocol::ReasoningBlock::OPENAI_RESPONSES),
            "Responses reasoning replay count"
        );
        let effort_on = self.effort != ReasoningEffort::Off;
        assert_eq!(body.get("reasoning").is_some(), effort_on);
        if effort_on {
            assert_eq!(body["reasoning"]["effort"], self.effort.label());
        }
        if self.endpoint.kind == ProviderKind::Codex {
            assert_eq!(body["store"], false, "Codex requests are stateless");
            for field in ["temperature", "top_p", "max_output_tokens"] {
                assert!(body.get(field).is_none(), "Codex body has {field}");
            }
        }
    }

    fn check_chat(&self, body: &Value) {
        let messages = body["messages"].as_array().expect("messages array");
        let mut sources = self.messages.iter().filter(|m| m.role == Role::Assistant);
        let mut pending: Vec<&str> = Vec::new();
        for message in messages {
            let role = message["role"].as_str().expect("role");
            let allowed: &[&str] = match role {
                "assistant" => &["role", "content", "tool_calls"],
                "tool" => &["role", "content", "tool_call_id"],
                "system" | "user" => &["role", "content"],
                other => panic!("role {other:?}"),
            };
            let extra: Vec<&String> = message
                .as_object()
                .expect("message object")
                .keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .collect();
            if role == "assistant" {
                let source = sources.next().expect("assistant message has a source");
                match chat_replay_field(source, self.origin) {
                    Some(field) => {
                        assert_eq!(extra, [field], "replay field: {message}");
                        assert_eq!(
                            message[field],
                            source.reasoning_content.as_deref().unwrap_or_default(),
                            "replayed reasoning changed"
                        );
                    }
                    None => assert!(extra.is_empty(), "foreign reasoning replayed: {message}"),
                }
            } else {
                assert!(extra.is_empty(), "internal fields leaked: {message}");
            }
            match role {
                "assistant" => {
                    assert!(pending.is_empty(), "tool calls unanswered: {body}");
                    for call in message["tool_calls"].as_array().into_iter().flatten() {
                        let args = call["function"]["arguments"].as_str().expect("arguments");
                        assert!(
                            serde_json::from_str::<Value>(args).is_ok(),
                            "arguments: {args}"
                        );
                        pending.push(call["id"].as_str().expect("call id"));
                    }
                }
                "tool" => {
                    let id = message["tool_call_id"].as_str().expect("tool_call_id");
                    assert_eq!(
                        pending.first(),
                        Some(&id),
                        "tool result out of order: {body}"
                    );
                    pending.remove(0);
                }
                _ => assert!(
                    pending.is_empty(),
                    "{role} message between call and result: {body}"
                ),
            }
        }
        assert!(
            sources.next().is_none(),
            "assistant message dropped: {body}"
        );
        let effort_field = body.get("reasoning_effort");
        if self.endpoint.kind == ProviderKind::Copilot {
            assert!(
                effort_field.is_none(),
                "Copilot chat body has reasoning_effort"
            );
            assert!(body.get("chat_template_kwargs").is_none());
        } else if self.effort != ReasoningEffort::Off {
            assert_eq!(effort_field, Some(&json!(self.effort.label())));
        } else {
            assert!(effort_field.is_none_or(|value| value == "none"));
        }
    }

    fn reasoning_blocks(&self, provider: &str) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .flat_map(|m| m.reasoning_details.iter().flatten())
            .filter(|block| block.provider == provider)
            .count()
    }
}

/// The field Chat Completions reasoning of `message` is replayed in, when
/// it was produced by the request's own origin.
fn chat_replay_field<'a>(message: &'a Message, origin: &Value) -> Option<&'a str> {
    message
        .reasoning_details
        .iter()
        .flatten()
        .find_map(|block| {
            (block.provider == protocol::ReasoningBlock::CHAT_COMPLETIONS
                && block.data["origin"] == *origin)
                .then(|| block.data["field"].as_str())
                .flatten()
                .filter(|field| {
                    matches!(*field, "reasoning_content" | "reasoning" | "reasoning_text")
                })
        })
}

fn assert_no_internal_fields(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                assert!(
                    !matches!(
                        key.as_str(),
                        "tool_metadata"
                            | "is_error"
                            | "reasoning_details"
                            | "attachments"
                            | "internal"
                    ),
                    "internal field {key} leaked"
                );
                assert_no_internal_fields(value);
            }
        }
        Value::Array(values) => values.iter().for_each(assert_no_internal_fields),
        _ => {}
    }
}

fn assert_no_blank_text_blocks(value: &Value) {
    match value {
        Value::Object(map) => {
            if map.get("type") == Some(&json!("text")) {
                let text = map.get("text").and_then(Value::as_str).unwrap_or_default();
                assert!(!text.trim().is_empty(), "blank text block: {value}");
            }
            map.values().for_each(assert_no_blank_text_blocks);
        }
        Value::Array(values) => values.iter().for_each(assert_no_blank_text_blocks),
        _ => {}
    }
}

fn block_ids(message: &Value, kind: &str, key: &str) -> Vec<String> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == kind)
        .filter_map(|block| block[key].as_str().map(str::to_owned))
        .collect()
}

fn strings(value: &Value) -> BTreeSet<&str> {
    fn walk<'a>(value: &'a Value, out: &mut BTreeSet<&'a str>) {
        match value {
            Value::String(s) => {
                out.insert(s);
            }
            Value::Array(values) => values.iter().for_each(|v| walk(v, out)),
            Value::Object(map) => map.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(value, &mut out);
    out
}

fn count_key(value: &Value, key: &str) -> usize {
    count_where(value, |v| v.get(key).is_some())
}

fn count_where(value: &Value, matches: impl Fn(&Value) -> bool + Copy) -> usize {
    let own = usize::from(value.is_object() && matches(value));
    own + match value {
        Value::Object(map) => map.values().map(|v| count_where(v, matches)).sum(),
        Value::Array(values) => values.iter().map(|v| count_where(v, matches)).sum(),
        _ => 0,
    }
}

fn strip_cache_markers(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| *key != "cache_control")
                .map(|(key, value)| (key.clone(), strip_cache_markers(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(strip_cache_markers).collect()),
        other => other.clone(),
    }
}

/// The cached prefix of `before` is unchanged in `after`.
fn assert_prefix_stable(wire: WireApi, before: &Value, after: &Value) {
    let before = strip_cache_markers(before);
    let after = strip_cache_markers(after);
    let (fields, list): (&[&str], &str) = match wire {
        WireApi::AnthropicMessages => (&["system", "tools"], "messages"),
        WireApi::OpenAiResponses => (&["instructions", "tools", "prompt_cache_key"], "input"),
        WireApi::ChatCompletions => (&["tools"], "messages"),
    };
    for field in fields {
        assert_eq!(
            before.get(field),
            after.get(field),
            "cached `{field}` drifted on {wire:?}"
        );
    }
    let empty = Vec::new();
    let before_items = before[list].as_array().unwrap_or(&empty);
    let after_items = after[list].as_array().unwrap_or(&empty);
    assert!(
        after_items.len() >= before_items.len(),
        "{wire:?} {list} shrank from {} to {}",
        before_items.len(),
        after_items.len()
    );
    for (index, (b, a)) in before_items.iter().zip(after_items).enumerate() {
        assert_eq!(b, a, "cached {list}[{index}] drifted on {wire:?}");
    }
}
