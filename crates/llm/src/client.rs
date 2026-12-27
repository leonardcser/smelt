use crate::image_fit::ImageFitter;
use crate::{
    anthropic, api_key_auth, apply_response_format, chat_completions, clamp_prompt_cache_key,
    codex, copilot, endpoint_url, kimi_code, openai, retry_delay_for, ApiKeyAuth, CacheConfig,
    CancellationToken, ChatResponse, ChatResponseMetadata, ModelConfig, ProviderError,
    ProviderKind, ProviderStreamEvent, ResponseFormat, StreamParser, ToolDefinition, WireApi,
};
use protocol::clock::{Clock, RealClock};
use protocol::{Message, ReasoningEffort};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Carries chat requests to a server. Production uses `reqwest` directly;
/// deterministic harnesses install a transport that answers in-process.
pub trait ChatTransport: Send + Sync {
    fn send(
        &self,
        request: reqwest::Request,
    ) -> Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>>;
}

/// HTTP client wrapper for provider chat integrations. Clones share one
/// connection pool and the images already made to fit an API.
#[derive(Clone)]
pub struct ProviderClient {
    client: reqwest::Client,
    transport: Option<Arc<dyn ChatTransport>>,
    clock: Arc<dyn Clock>,
    images: ImageFitter,
}

impl ProviderClient {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            transport: None,
            clock: Arc::new(RealClock),
            images: ImageFitter::default(),
        }
    }

    pub fn with_transport(mut self, transport: Option<Arc<dyn ChatTransport>>) -> Self {
        self.transport = transport;
        self
    }

    /// Time request attempts and retry deadlines with `clock`.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    fn now_secs(&self) -> u64 {
        protocol::clock::unix_time_ms(self.clock.as_ref()) / 1000
    }

    fn elapsed_since(&self, start: std::time::Instant) -> Duration {
        self.clock.instant_now().saturating_duration_since(start)
    }

    async fn send_chat(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        match &self.transport {
            None => request.send().await.map_err(|e| e.to_string()),
            Some(transport) => {
                let request = request.build().map_err(|e| e.to_string())?;
                transport.send(request).await
            }
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn fetch_context_window_anthropic(
        &self,
        api_base: &str,
        api_key: &str,
        model: &str,
    ) -> Result<Option<u32>, reqwest::Error> {
        let url = format!(
            "{}/models/{}",
            crate::endpoint::trim_api_base(api_base),
            model
        );
        let resp = self
            .client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await?;
        if matches!(resp.status().as_u16(), 404 | 405) {
            return Ok(None);
        }
        let data: Value = resp.error_for_status()?.json().await?;
        Ok(data["max_input_tokens"].as_u64().map(|v| v as u32))
    }

    pub async fn fetch_context_window_openai_compatible(
        &self,
        api_base: &str,
        api_key: &str,
        model: &str,
    ) -> Result<Option<u32>, reqwest::Error> {
        let url = format!("{}/models", crate::endpoint::trim_api_base(api_base));
        let mut req = self.client.get(&url);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        let resp = req.send().await?;
        if matches!(resp.status().as_u16(), 404 | 405) {
            return Ok(None);
        }
        let data: Value = resp.error_for_status()?.json().await?;
        Ok(context_window_from_models(&data, model))
    }
    pub async fn chat(
        &self,
        request: ChatRequest<'_>,
        opts: &ChatOptions<'_>,
    ) -> Result<ChatResponse, ProviderError> {
        let mut prepared = {
            let _perf = smelt_perf::perf::begin("provider:request:build_body");
            request.prepare(opts.on_delta.is_some())?
        };
        if prepared.wire_api == WireApi::AnthropicMessages {
            prepared.body = tokio::select! {
                biased;
                _ = opts.cancel.cancelled() => return Err(ProviderError::Cancelled),
                body = anthropic::fit_images(prepared.body, &self.images) => body,
            };
        }
        let transport = HttpChatRequest {
            headers: request.provider.headers(&prepared, request.model),
            url: prepared.url,
            provider_kind: request.provider.kind(),
            wire_api: prepared.wire_api,
            model: request.model,
            body: prepared.body,
            use_stream: prepared.stream,
        };
        let mut response = self.chat_http(transport, opts).await?;
        if let Some(origin) = prepared.reasoning_origin {
            for block in response.reasoning_details.iter_mut().flatten() {
                if block.provider == protocol::ReasoningBlock::CHAT_COMPLETIONS {
                    block.data["origin"] = origin.clone();
                }
            }
        }
        Ok(response)
    }
}

fn context_window_from_models(data: &Value, model: &str) -> Option<u32> {
    let models = data["data"].as_array()?;
    // A real model ID takes precedence over another model's alias.
    let entry = models
        .iter()
        .find(|entry| entry["id"] == model)
        .or_else(|| {
            models
                .iter()
                .find(|entry| models_entry_matches(entry, model))
        })?;
    context_window_from_models_entry(entry)
}

pub fn context_window_from_models_entry(entry: &Value) -> Option<u32> {
    // llama.cpp reports the serving slot in n_ctx, not the training limit n_ctx_train.
    [
        &entry["meta"]["n_ctx"],
        &entry["max_model_len"],
        &entry["context_length"],
        &entry["context_window"],
        &entry["max_context_length"],
    ]
    .into_iter()
    .find_map(|v| u32::try_from(v.as_u64()?).ok().filter(|n| *n > 0))
    .or_else(|| {
        let args = entry["status"]["args"].as_array()?;
        let pair = args.windows(2).find(|pair| pair[0] == "--ctx-size")?;
        pair[1].as_str()?.parse().ok().filter(|n| *n > 0)
    })
}

/// Kimi puts the human-facing name in `display_name` and a stable backend slug
/// in `id`, so accept either.
pub fn models_entry_matches(entry: &Value, model: &str) -> bool {
    let eq = |field: &str| {
        entry[field]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(model))
    };
    eq("id")
        || eq("display_name")
        || entry["aliases"]
            .as_array()
            .is_some_and(|aliases| aliases.iter().any(|alias| alias == model))
}

/// Retries of requests that got no successful status.
const MAX_REQUEST_RETRIES: usize = 9;
/// Retries of requests whose response failed.
const MAX_RESPONSE_RETRIES: usize = 5;
const MAX_CYBER_POLICY_RETRIES: usize = 3;

#[derive(Default)]
struct RetryState {
    request_attempt: usize,
    standard_retries: usize,
    cyber_policy_retries: usize,
    malformed_retries: usize,
}

impl RetryState {
    fn schedule_provider_retry(
        &mut self,
        error: &ProviderError,
        standard_retry_limit: usize,
        retry_after: Option<Duration>,
        now_secs: u64,
    ) -> Option<Duration> {
        let is_malformed = matches!(error, ProviderError::MalformedResponse { .. });
        if is_malformed && self.malformed_retries >= 2 {
            return None;
        }
        let is_cyber_policy = matches!(error, ProviderError::CyberPolicy { .. });
        let (retry_attempt, retry_limit) = if is_cyber_policy {
            (self.cyber_policy_retries, MAX_CYBER_POLICY_RETRIES)
        } else {
            (self.standard_retries, standard_retry_limit)
        };
        if retry_attempt >= retry_limit {
            return None;
        }

        let delay = retry_delay_for(error, retry_attempt, retry_after, now_secs)?;
        if is_cyber_policy {
            self.cyber_policy_retries += 1;
        } else {
            self.standard_retries += 1;
        }
        if is_malformed {
            self.malformed_retries += 1;
        }
        self.request_attempt += 1;
        Some(delay)
    }
}

impl ProviderClient {
    async fn chat_http(
        &self,
        request: HttpChatRequest<'_>,
        opts: &ChatOptions<'_>,
    ) -> Result<ChatResponse, ProviderError> {
        let body = {
            let _perf = smelt_perf::perf::begin("provider:request:serialize_json");
            bytes::Bytes::from(
                serde_json::to_vec(&request.body).expect("JSON values always serialize"),
            )
        };

        let mut retry_state = RetryState::default();
        loop {
            let number = retry_state.request_attempt;
            let attempt = self.attempt(&request, body.clone(), opts).await;
            if let Some(on_attempt) = opts.on_attempt {
                on_attempt(RequestAttemptInfo {
                    url: &request.url,
                    provider_kind: request.provider_kind,
                    model: request.model,
                    body: &request.body,
                    body_bytes: body.len(),
                    attempt: (number as u32).saturating_add(1),
                    elapsed_ms: attempt.elapsed.as_millis() as u64,
                    result: attempt.result.as_ref(),
                    http_status: attempt.http_status,
                    error_body: attempt.error_body.as_deref(),
                    raw_response: attempt.raw_response.as_ref(),
                });
            }
            let error = match attempt.result {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            // Streamed output is only a draft. Replaying the unchanged request
            // after a retryable failure is safe once the whole draft is rejected.
            let malformed = matches!(error, ProviderError::MalformedResponse { .. });
            if malformed || (attempt.streamed && !matches!(error, ProviderError::Cancelled)) {
                if let Some(on_delta) = opts.on_delta {
                    on_delta(ProviderStreamEvent::DraftRejected);
                }
            }
            let Some(delay) = retry_state.schedule_provider_retry(
                &error,
                attempt.retry_limit,
                attempt.retry_after,
                self.now_secs(),
            ) else {
                return Err(error);
            };
            emit_retry(opts, delay, number);
            wait_retry(opts, delay).await?;
        }
    }

    /// Send the request once and read the whole response.
    async fn attempt(
        &self,
        request: &HttpChatRequest<'_>,
        body: bytes::Bytes,
        opts: &ChatOptions<'_>,
    ) -> Attempt {
        let start = self.clock.instant_now();
        let failed = |error| Attempt {
            result: Err(error),
            elapsed: self.elapsed_since(start),
            http_status: None,
            error_body: None,
            raw_response: None,
            retry_limit: MAX_REQUEST_RETRIES,
            retry_after: None,
            streamed: false,
        };

        let mut req = self
            .client
            .post(&request.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        for (name, value) in &request.headers {
            req = req.header(*name, value);
        }
        let sent = tokio::select! {
            biased;
            _ = opts.cancel.cancelled() => return failed(ProviderError::Cancelled),
            sent = self.send_chat(req) => sent,
        };
        let resp = match sent {
            Ok(resp) => resp,
            Err(message) => return failed(ProviderError::Network(message)),
        };

        let http_status = Some(resp.status().as_u16());
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let retry_after = crate::parse_retry_after(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            let error =
                ProviderError::from_http_at(code, text.clone(), retry_after, self.now_secs());
            return Attempt {
                http_status,
                error_body: Some(text),
                retry_after,
                ..failed(error)
            };
        }

        let codex_turn_state = resp
            .headers()
            .get("x-codex-turn-state")
            .and_then(|val| val.to_str().ok())
            .map(str::to_string);
        let streamed = std::sync::atomic::AtomicBool::new(false);
        let mut error_body = None;
        let mut raw_response = None;
        let parsed = if request.use_stream {
            let on_delta = |delta: ProviderStreamEvent<'_>| {
                streamed.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(on_delta) = opts.on_delta {
                    on_delta(delta);
                }
            };
            StreamParser::new(request.wire_api, self.now_secs())
                .read(resp, opts.cancel, &on_delta)
                .await
        } else {
            match resp.text().await {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(data) => {
                        let parsed = request.wire_api.parse_response(&data);
                        raw_response = Some(data);
                        parsed
                    }
                    Err(error) => {
                        error_body = Some(text);
                        Err(ProviderError::InvalidResponse(error.to_string()))
                    }
                },
                Err(error) => Err(ProviderError::InvalidResponse(error.to_string())),
            }
        };
        let elapsed = self.elapsed_since(start);
        let result = parsed
            .and_then(|parsed| parsed.validate().map(|()| parsed))
            .map(|parsed| {
                let tokens_per_sec = parsed
                    .usage
                    .completion_tokens
                    .and_then(|tokens| crate::tokens_per_sec(tokens, elapsed));
                ChatResponse::from_parsed(
                    parsed,
                    tokens_per_sec,
                    ChatResponseMetadata {
                        codex_turn_state,
                        ..Default::default()
                    },
                )
            });
        Attempt {
            raw_response: raw_response.filter(|_| result.is_ok()),
            result,
            elapsed,
            http_status,
            error_body,
            retry_limit: MAX_RESPONSE_RETRIES,
            retry_after: None,
            streamed: streamed.into_inner(),
        }
    }
}

/// One request and what came back.
struct Attempt {
    result: Result<ChatResponse, ProviderError>,
    elapsed: Duration,
    http_status: Option<u16>,
    error_body: Option<String>,
    raw_response: Option<Value>,
    retry_limit: usize,
    /// The wait the provider asked for.
    retry_after: Option<Duration>,
    /// Whether part of the response reached `on_delta`.
    streamed: bool,
}

type RequestHeaders = Vec<(&'static str, String)>;

fn bearer(token: &str) -> (&'static str, String) {
    ("Authorization", format!("Bearer {token}"))
}

/// Headers of a Codex request. ChatGPT derives prompt cache affinity from the
/// `session-id` header, so it carries the body's `prompt_cache_key`.
fn codex_request_headers(
    tokens: &codex::CodexTokens,
    turn_state: Option<&str>,
    session_id: Option<&str>,
    model: &str,
    service_tier: Option<&str>,
) -> RequestHeaders {
    let mut headers = vec![
        ("Accept", "text/event-stream".to_string()),
        bearer(&tokens.access_token),
        ("originator", codex::ORIGINATOR.to_string()),
    ];
    if let Some(account_id) = tokens.account_id.as_deref() {
        headers.push(("ChatGPT-Account-ID", account_id.to_string()));
    }
    if let Some(ts) = turn_state {
        headers.push(("x-codex-turn-state", ts.to_string()));
    }
    if let Some(session_id) = session_id {
        headers.push(("session-id", session_id.to_string()));
    }
    let routing_hint = match service_tier {
        Some(service_tier) => format!("model={model};tier={service_tier}"),
        None => format!("model={model}"),
    };
    if reqwest::header::HeaderValue::from_str(&routing_hint).is_ok() {
        headers.push(("x-codex-routing-hint", routing_hint));
    }
    headers
}

fn copilot_request_headers(
    tokens: &copilot::CopilotTokens,
    initiator: CopilotInitiator,
    has_images: bool,
) -> RequestHeaders {
    let mut headers = vec![bearer(&tokens.access_token)];
    headers.extend(copilot::base_headers().map(|(name, value)| (name, value.to_string())));
    headers.push(("X-Initiator", initiator.as_header().to_string()));
    headers.push(("Openai-Intent", "conversation-edits".to_string()));
    if has_images {
        headers.push(("Copilot-Vision-Request", "true".to_string()));
    }
    headers
}

fn copilot_chat_completions_body(
    messages: &[Message],
    tools: &[ToolDefinition],
    target: &chat_completions::Target<'_>,
    effort: ReasoningEffort,
    config: &ModelConfig,
) -> serde_json::Value {
    let mut body = chat_completions::build_body(messages, tools, target, effort, config);
    if let Some(obj) = body.as_object_mut() {
        obj.remove("chat_template_kwargs");
        obj.remove("reasoning_effort");
    }
    body
}

fn copilot_body(
    wire: WireApi,
    messages: &[Message],
    tools: &[ToolDefinition],
    target: &chat_completions::Target<'_>,
    effort: ReasoningEffort,
    config: &ModelConfig,
    cache: &CacheConfig,
) -> serde_json::Value {
    match wire {
        WireApi::ChatCompletions => {
            copilot_chat_completions_body(messages, tools, target, effort, config)
        }
        WireApi::OpenAiResponses => {
            let mut body = openai::build_body(messages, tools, target.model, effort, config);
            body["store"] = serde_json::json!(false);
            body
        }
        WireApi::AnthropicMessages => {
            anthropic::build_body(messages, tools, target.model, effort, config, cache)
        }
    }
}

pub struct ChatRequest<'a> {
    pub provider: ChatProvider<'a>,
    pub api_base: &'a str,
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
    pub effort: ReasoningEffort,
    pub config: &'a ModelConfig,
    pub cache: CacheConfig,
    pub response_format: Option<ResponseFormat>,
    /// Accelerated-inference preference, filtered against provider and model capabilities.
    pub fast_mode: bool,
}

/// A [`ChatRequest`] as [`ProviderClient::chat`] sends it.
#[derive(Debug, Clone)]
pub struct PreparedRequest {
    pub url: String,
    pub wire_api: WireApi,
    pub body: Value,
    /// Whether the response streams as server-sent events.
    pub stream: bool,
    /// The clamped `prompt_cache_key`, which Codex also sends as its session header.
    pub prompt_cache_key: Option<String>,
    pub service_tier: Option<&'static str>,
    /// Recorded on Chat Completions reasoning in the reply, so it is replayed
    /// only to the same provider, endpoint and model.
    pub reasoning_origin: Option<Value>,
}

impl ChatRequest<'_> {
    /// Build the URL and finished body. `stream` asks for a streamed
    /// response; Codex always streams.
    pub fn prepare(&self, stream: bool) -> Result<PreparedRequest, ProviderError> {
        let provider_kind = self.provider.kind();
        let mut wire_api = provider_kind.wire_api();
        let mut reasoning_origin = None;
        let (url, mut body) = match provider_kind {
            ProviderKind::OpenAiCompatible => {
                let url = endpoint_url(self.api_base, "chat/completions");
                let target = chat_completions::Target::new(provider_kind, &url, self.model);
                let body = chat_completions::build_body(
                    self.messages,
                    self.tools,
                    &target,
                    self.effort.clone(),
                    self.config,
                );
                reasoning_origin = Some(target.origin);
                (url, body)
            }
            ProviderKind::OpenAi => {
                let url = endpoint_url(self.api_base, "responses");
                let body = openai::build_body(
                    self.messages,
                    self.tools,
                    self.model,
                    self.effort.clone(),
                    self.config,
                );
                (url, body)
            }
            ProviderKind::AnthropicCompatible
            | ProviderKind::Anthropic
            | ProviderKind::KimiCode => {
                let url = endpoint_url(self.api_base, "messages");
                let body = anthropic::build_body(
                    self.messages,
                    self.tools,
                    self.model,
                    self.effort.clone(),
                    self.config,
                    &self.cache,
                );
                (url, body)
            }
            ProviderKind::Codex => {
                let url = endpoint_url(self.api_base, "responses");
                let body = openai::build_codex_body(
                    self.messages,
                    self.tools,
                    self.model,
                    self.effort.clone(),
                    self.config,
                );
                (url, body)
            }
            ProviderKind::Copilot => {
                let Some((tokens, wire)) = self.provider.copilot_transport() else {
                    return Err(ProviderError::InvalidResponse(
                        "copilot chat requires Copilot credentials".to_string(),
                    ));
                };
                wire_api = wire;
                let url = wire.copilot_url(&tokens.api_base);
                let target = chat_completions::Target::new(provider_kind, &url, self.model);
                let body = copilot_body(
                    wire,
                    self.messages,
                    self.tools,
                    &target,
                    self.effort.clone(),
                    self.config,
                    &self.cache,
                );
                if wire == WireApi::ChatCompletions {
                    reasoning_origin = Some(target.origin);
                }
                (url, body)
            }
        };

        if let Some(fmt) = self.response_format.as_ref() {
            apply_response_format(&mut body, wire_api, fmt);
        }
        let prompt_cache_key = self
            .cache
            .prompt_cache_key
            .as_deref()
            .filter(|_| matches!(provider_kind, ProviderKind::OpenAi | ProviderKind::Codex))
            .map(clamp_prompt_cache_key);
        if let Some(ref key) = prompt_cache_key {
            body["prompt_cache_key"] = serde_json::json!(key);
        }
        let service_tier = (provider_kind == ProviderKind::Codex
            && self.fast_mode
            && self.config.supports_fast_mode == Some(true))
        .then_some(codex::FAST_SERVICE_TIER);
        if let Some(service_tier) = service_tier {
            body["service_tier"] = serde_json::json!(service_tier);
        }

        let stream = stream || provider_kind == ProviderKind::Codex;
        if stream {
            body["stream"] = serde_json::json!(true);
            if provider_kind == ProviderKind::OpenAiCompatible {
                body["stream_options"] = serde_json::json!({"include_usage": true});
            }
        }

        Ok(PreparedRequest {
            url,
            wire_api,
            body,
            stream,
            prompt_cache_key,
            service_tier,
            reasoning_origin,
        })
    }
}

#[derive(Clone, Copy)]
pub struct ChatProvider<'a> {
    kind: ChatProviderKind<'a>,
}

#[derive(Clone, Copy)]
enum ChatProviderKind<'a> {
    ApiKey {
        kind: ProviderKind,
        api_key: &'a str,
    },
    KimiCode {
        access_token: &'a str,
        headers: &'a kimi_code::KimiHeaders,
    },
    Codex {
        tokens: &'a codex::CodexTokens,
        turn_state: Option<&'a str>,
    },
    Copilot {
        tokens: &'a copilot::CopilotTokens,
        wire: WireApi,
        initiator: CopilotInitiator,
        has_images: bool,
    },
    None {
        kind: ProviderKind,
    },
}

impl<'a> ChatProvider<'a> {
    pub fn api_key(kind: ProviderKind, api_key: &'a str) -> Self {
        Self {
            kind: ChatProviderKind::ApiKey { kind, api_key },
        }
    }

    pub fn kimi_code(access_token: &'a str, headers: &'a kimi_code::KimiHeaders) -> Self {
        Self {
            kind: ChatProviderKind::KimiCode {
                access_token,
                headers,
            },
        }
    }

    pub fn codex(tokens: &'a codex::CodexTokens, turn_state: Option<&'a str>) -> Self {
        Self {
            kind: ChatProviderKind::Codex { tokens, turn_state },
        }
    }

    pub fn copilot(
        tokens: &'a copilot::CopilotTokens,
        model: &str,
        model_metadata: Option<&copilot::CopilotModel>,
        initiator: CopilotInitiator,
        has_images: bool,
    ) -> Self {
        Self {
            kind: ChatProviderKind::Copilot {
                tokens,
                wire: copilot::select_wire_api(model, model_metadata),
                initiator,
                has_images,
            },
        }
    }

    pub fn none(kind: ProviderKind) -> Self {
        Self {
            kind: ChatProviderKind::None { kind },
        }
    }

    fn kind(&self) -> ProviderKind {
        match self.kind {
            ChatProviderKind::ApiKey { kind, .. } | ChatProviderKind::None { kind } => kind,
            ChatProviderKind::KimiCode { .. } => ProviderKind::KimiCode,
            ChatProviderKind::Codex { .. } => ProviderKind::Codex,
            ChatProviderKind::Copilot { .. } => ProviderKind::Copilot,
        }
    }

    fn headers(&self, prepared: &PreparedRequest, model: &str) -> RequestHeaders {
        let mut headers = match self.kind {
            ChatProviderKind::ApiKey { kind, api_key } => match api_key_auth(kind, api_key) {
                Some(ApiKeyAuth::Bearer) => vec![bearer(api_key)],
                Some(ApiKeyAuth::XApiKey) => vec![("x-api-key", api_key.to_string())],
                None => Vec::new(),
            },
            ChatProviderKind::KimiCode {
                access_token,
                headers,
            } => headers
                .iter()
                .map(|(name, value)| (name, value.to_string()))
                .chain([bearer(access_token)])
                .collect(),
            ChatProviderKind::Codex { tokens, turn_state } => codex_request_headers(
                tokens,
                turn_state,
                prepared.prompt_cache_key.as_deref(),
                model,
                prepared.service_tier,
            ),
            ChatProviderKind::Copilot {
                tokens,
                initiator,
                has_images,
                ..
            } => copilot_request_headers(tokens, initiator, has_images),
            ChatProviderKind::None { .. } => Vec::new(),
        };
        if prepared.wire_api.is_anthropic() {
            headers.push(("anthropic-version", "2023-06-01".to_string()));
        }
        headers
    }

    fn copilot_transport(&self) -> Option<(&'a copilot::CopilotTokens, WireApi)> {
        match self.kind {
            ChatProviderKind::Copilot { tokens, wire, .. } => Some((tokens, wire)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotInitiator {
    User,
    Agent,
}

impl CopilotInitiator {
    fn as_header(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

#[derive(Clone, Default)]
pub struct ChatRequestOptions {
    pub response_format: Option<ResponseFormat>,
    pub cache: CacheConfig,
    /// Accelerated-inference preference, filtered by the provider client.
    pub fast_mode: bool,
}

pub struct ChatOptions<'a> {
    pub cancel: &'a CancellationToken,
    pub on_retry: Option<&'a (dyn Fn(Duration, u32) + Send + Sync)>,
    pub on_delta: Option<&'a (dyn Fn(ProviderStreamEvent<'_>) + Send + Sync)>,
    pub on_attempt: Option<&'a (dyn Fn(RequestAttemptInfo<'_>) + Send + Sync)>,
}

struct HttpChatRequest<'a> {
    url: String,
    provider_kind: ProviderKind,
    wire_api: WireApi,
    model: &'a str,
    body: Value,
    use_stream: bool,
    headers: RequestHeaders,
}

impl<'a> ChatOptions<'a> {
    pub fn new(cancel: &'a CancellationToken) -> Self {
        Self {
            cancel,
            on_retry: None,
            on_delta: None,
            on_attempt: None,
        }
    }
}

async fn wait_retry(opts: &ChatOptions<'_>, delay: Duration) -> Result<(), ProviderError> {
    tokio::select! {
        biased;
        _ = opts.cancel.cancelled() => Err(ProviderError::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

pub fn emit_retry(opts: &ChatOptions<'_>, delay: Duration, attempt: usize) {
    if let Some(f) = opts.on_retry {
        f(delay, (attempt + 1) as u32);
    }
}

/// Snapshot of one provider request attempt, delivered to request audit hooks
/// after the attempt finishes.
pub struct RequestAttemptInfo<'a> {
    pub url: &'a str,
    pub provider_kind: ProviderKind,
    pub model: &'a str,
    pub body: &'a serde_json::Value,
    /// Size of `body` as sent, in bytes.
    pub body_bytes: usize,
    /// One-based number of this attempt within the logical request.
    pub attempt: u32,
    pub elapsed_ms: u64,
    pub result: Result<&'a ChatResponse, &'a ProviderError>,
    /// HTTP status returned by the provider, when a response was received.
    pub http_status: Option<u16>,
    /// Raw HTTP error body, capped by the request log writer.
    pub error_body: Option<&'a str>,
    /// Verbatim non-streaming response body, available only for non-streaming
    /// requests.
    pub raw_response: Option<&'a serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Content, Role};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn user_msg(text: &str) -> Message {
        Message {
            role: Role::User,
            content: Some(Content::Text(text.into())),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    fn header_value<'a>(headers: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn emit_retry_reports_one_based_retry_count() {
        let cancel = CancellationToken::new();
        let seen = std::sync::Mutex::new(Vec::new());
        let on_retry = |delay, attempt| seen.lock().unwrap().push((delay, attempt));
        let mut opts = ChatOptions::new(&cancel);
        opts.on_retry = Some(&on_retry);

        emit_retry(&opts, Duration::from_secs(2), 0);
        emit_retry(&opts, Duration::from_secs(4), 1);

        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Duration::from_secs(2), 1), (Duration::from_secs(4), 2)]
        );
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended before headers");
            request.extend_from_slice(&chunk[..read]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        while request.len() < header_end + content_length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended before body");
            request.extend_from_slice(&chunk[..read]);
        }
        (
            headers,
            request[header_end..header_end + content_length].to_vec(),
        )
    }

    #[test]
    fn malformed_retries_share_the_standard_budget_and_stop_after_two() {
        let error = ProviderError::MalformedResponse {
            issue: "invalid arguments".into(),
            finish_reason: Some("length".into()),
            stop_reason: None,
            system_fingerprint: None,
            usage: Default::default(),
        };
        let mut retries = RetryState::default();
        assert!(retries
            .schedule_provider_retry(&error, 5, None, 0)
            .is_some());
        assert!(retries
            .schedule_provider_retry(&error, 5, None, 0)
            .is_some());
        assert!(retries
            .schedule_provider_retry(&error, 5, None, 0)
            .is_none());
        assert_eq!(retries.standard_retries, 2);
        let mut retries = RetryState {
            standard_retries: 4,
            ..Default::default()
        };
        assert!(retries
            .schedule_provider_retry(&error, 5, None, 0)
            .is_some());
        assert!(retries
            .schedule_provider_retry(&error, 5, None, 0)
            .is_none());
        assert_eq!(retries.malformed_retries, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_backoff_honors_cancellation_and_outer_deadline() {
        let cancel = CancellationToken::new();
        let opts = ChatOptions::new(&cancel);
        assert!(tokio::time::timeout(
            Duration::from_millis(10),
            wait_retry(&opts, Duration::from_secs(30))
        )
        .await
        .is_err());
        cancel.cancel();
        assert!(matches!(
            wait_retry(&opts, Duration::from_secs(30)).await,
            Err(ProviderError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn malformed_nonstream_response_retries_without_changing_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (_, request) = read_http_request(&mut stream).await;
                bodies.push(request);
                let message = if index == 0 {
                    json!({"tool_calls": [
                        {"id": "valid", "type": "function", "function": {"name": "probe", "arguments": "{}"}},
                        {"id": "invalid", "type": "function", "function": {"name": "probe", "arguments": "{\"private-argument\":"}}
                    ]})
                } else {
                    json!({"content": "recovered"})
                };
                let body = json!({"choices": [{"message": message, "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 2}}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            bodies
        });
        let cancel = CancellationToken::new();
        let attempts = std::sync::Mutex::new(Vec::new());
        let on_attempt = |info: RequestAttemptInfo<'_>| {
            if let Err(error) = info.result {
                attempts.lock().unwrap().push(error.clone());
            }
        };
        let mut opts = ChatOptions::new(&cancel);
        opts.on_attempt = Some(&on_attempt);
        let response = ProviderClient::new(crate::http_client())
            .chat(
                ChatRequest {
                    provider: ChatProvider::api_key(ProviderKind::OpenAiCompatible, "test-only"),
                    api_base: &api_base,
                    model: "custom-model",
                    messages: &[user_msg("test")],
                    tools: &[],
                    effort: ReasoningEffort::Off,
                    config: &ModelConfig::default(),
                    cache: CacheConfig::default(),
                    response_format: None,
                    fast_mode: false,
                },
                &opts,
            )
            .await
            .unwrap();
        assert_eq!(response.content.as_deref(), Some("recovered"));
        let bodies = server.await.unwrap();
        assert_eq!(bodies[0], bodies[1]);
        let errors = attempts.into_inner().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(!format!("{:?}", errors[0]).contains("private-argument"));
        assert!(
            matches!(&errors[0], ProviderError::MalformedResponse { usage, finish_reason, .. }
            if usage.prompt_tokens == Some(3) && finish_reason.as_deref() == Some("stop"))
        );
    }

    #[tokio::test]
    async fn chat_completions_replays_nonstream_reasoning_on_new_turn_but_not_model_switch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (_, body) = read_http_request(&mut stream).await;
                bodies.push(serde_json::from_slice::<Value>(&body).unwrap());
                let message = if index == 0 {
                    json!({
                        "reasoning": "choose a tool",
                        "tool_calls": [{"id": "probe", "type": "function", "function": {"name": "probe", "arguments": "{}"}}],
                    })
                } else {
                    json!({"content": "finished"})
                };
                let body =
                    json!({"choices": [{"message": message, "finish_reason": "stop"}]}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            bodies
        });
        let client = ProviderClient::new(crate::http_client());
        let cancel = CancellationToken::new();
        let opts = ChatOptions::new(&cancel);
        let config = ModelConfig::default();
        let mut messages = vec![user_msg("first question")];
        for index in 0..4 {
            let response = client
                .chat(
                    ChatRequest {
                        provider: ChatProvider::api_key(
                            ProviderKind::OpenAiCompatible,
                            "test-only",
                        ),
                        api_base: &api_base,
                        model: if index == 3 {
                            "other-model"
                        } else {
                            "custom-model"
                        },
                        messages: &messages,
                        tools: &[],
                        effort: ReasoningEffort::Off,
                        config: &config,
                        cache: CacheConfig::default(),
                        response_format: None,
                        fast_mode: false,
                    },
                    &opts,
                )
                .await
                .unwrap();
            if index == 0 {
                assert_eq!(
                    response.reasoning_details.as_ref().unwrap()[0].data["field"],
                    "reasoning"
                );
            }
            let tool_calls = (!response.tool_calls.is_empty()).then_some(response.tool_calls);
            messages.push(Message::assistant_with_reasoning(
                response.content.map(Content::text),
                response.reasoning_content,
                response.reasoning_details,
                tool_calls,
            ));
            if index == 0 {
                messages.push(Message::tool("probe".into(), "tool result", false));
            } else if index == 1 {
                messages.push(user_msg("new question"));
            }
        }
        let bodies = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bodies[1]["messages"][1]["reasoning"], "choose a tool");
        assert_eq!(bodies[1]["messages"][1]["tool_calls"][0]["id"], "probe");
        assert_eq!(bodies[1]["messages"][2]["content"], "tool result");
        assert_eq!(bodies[2]["messages"][1]["reasoning"], "choose a tool");
        assert_eq!(bodies[2]["messages"][4]["content"], "new question");
        assert!(bodies[3]["messages"][1].get("reasoning").is_none());
        assert!(bodies
            .iter()
            .all(|body| !body.to_string().contains("reasoning_details")));
    }

    async fn spawn_sse_responses(
        events: Vec<String>,
        preceding_server_errors: usize,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let total_responses = preceding_server_errors + events.len();
        let server = tokio::spawn(async move {
            for response_index in 0..total_responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut stream).await;
                let response = if response_index < preceding_server_errors {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 9\r\nconnection: close\r\n\r\ntemporary".to_string()
                } else {
                    let event = &events[response_index - preceding_server_errors];
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        event.len(),
                        event
                    )
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            total_responses
        });
        (format!("http://{addr}"), server)
    }

    async fn request_openai_stream(
        api_base: &str,
        opts: &ChatOptions<'_>,
    ) -> Result<ChatResponse, ProviderError> {
        let messages = [user_msg("test")];
        fn ignore_delta(_: ProviderStreamEvent<'_>) {}
        let opts = ChatOptions {
            cancel: opts.cancel,
            on_retry: opts.on_retry,
            on_delta: Some(&ignore_delta),
            on_attempt: opts.on_attempt,
        };
        ProviderClient::new(crate::http_client())
            .chat(
                ChatRequest {
                    provider: ChatProvider::api_key(ProviderKind::OpenAi, "key"),
                    api_base,
                    model: "gpt-test",
                    messages: &messages,
                    tools: &[],
                    effort: ReasoningEffort::Off,
                    config: &ModelConfig::default(),
                    cache: CacheConfig::default(),
                    response_format: None,
                    fast_mode: false,
                },
                &opts,
            )
            .await
    }

    fn failed_response_event(code: &str, message: &str) -> String {
        format!(
            "data: {}\n\n",
            serde_json::json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": code,
                        "message": message,
                    }
                }
            })
        )
    }

    fn cyber_policy_event(message: &str) -> String {
        failed_response_event("cyber_policy", message)
    }

    fn completed_response_event() -> String {
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{}}}\n\n".to_string()
    }

    #[tokio::test(start_paused = true)]
    async fn cyber_policy_sse_is_classified_and_retried_three_times() {
        const MESSAGE: &str = "This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. To get authorized for security work, join the Trusted Access for Cyber program: https://chatgpt.com/cyber";
        let (api_base, server) = spawn_sse_responses(vec![cyber_policy_event(MESSAGE); 4], 0).await;
        let cancel = CancellationToken::new();
        let retries = std::sync::Mutex::new(Vec::new());
        let attempt_errors = std::sync::Mutex::new(Vec::new());
        let on_retry = |delay, attempt| retries.lock().unwrap().push((delay, attempt));
        let on_attempt = |info: RequestAttemptInfo<'_>| {
            if let Err(error) = info.result {
                attempt_errors.lock().unwrap().push(error.to_string());
            }
        };
        let mut opts = ChatOptions::new(&cancel);
        opts.on_retry = Some(&on_retry);
        opts.on_attempt = Some(&on_attempt);

        let error = match request_openai_stream(&api_base, &opts).await {
            Err(error) => error,
            Ok(_) => panic!("cyber policy response unexpectedly succeeded"),
        };

        assert_eq!(server.await.unwrap(), 4);
        assert!(matches!(error, ProviderError::CyberPolicy { .. }));
        assert_eq!(
            attempt_errors.into_inner().unwrap(),
            vec![error.to_string(); 4]
        );
        assert_eq!(
            retries.into_inner().unwrap(),
            vec![
                (Duration::from_millis(500), 1),
                (Duration::from_secs(1), 2),
                (Duration::from_secs(2), 3),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cyber_policy_retry_budget_is_independent_of_earlier_server_errors() {
        const MESSAGE: &str = "This content was flagged for possible cybersecurity risk.";
        let (api_base, server) = spawn_sse_responses(vec![cyber_policy_event(MESSAGE); 4], 1).await;
        let cancel = CancellationToken::new();
        let retries = std::sync::Mutex::new(Vec::new());
        let attempt_errors = std::sync::Mutex::new(Vec::new());
        let on_retry = |delay, attempt| retries.lock().unwrap().push((delay, attempt));
        let on_attempt = |info: RequestAttemptInfo<'_>| {
            if let Err(error) = info.result {
                attempt_errors.lock().unwrap().push(error.to_string());
            }
        };
        let mut opts = ChatOptions::new(&cancel);
        opts.on_retry = Some(&on_retry);
        opts.on_attempt = Some(&on_attempt);

        let error = match request_openai_stream(&api_base, &opts).await {
            Err(error) => error,
            Ok(_) => panic!("cyber policy response unexpectedly succeeded"),
        };

        assert_eq!(server.await.unwrap(), 5);
        assert!(matches!(error, ProviderError::CyberPolicy { .. }));
        assert_eq!(
            attempt_errors.into_inner().unwrap(),
            [
                vec!["server error 500: temporary".to_string()],
                vec![error.to_string(); 4]
            ]
            .concat()
        );
        assert_eq!(
            retries.into_inner().unwrap(),
            vec![
                (Duration::from_millis(500), 1),
                (Duration::from_millis(500), 2),
                (Duration::from_secs(1), 3),
                (Duration::from_secs(2), 4),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn overloaded_sse_is_retried_with_backoff_and_recovers() {
        const MESSAGE: &str = "Our servers are currently overloaded. Please try again later.";
        let overloaded = failed_response_event("server_error", MESSAGE);
        let events = vec![overloaded.clone(), overloaded, completed_response_event()];
        let (api_base, server) = spawn_sse_responses(events, 0).await;
        let cancel = CancellationToken::new();
        let retries = std::sync::Mutex::new(Vec::new());
        let attempt_errors = std::sync::Mutex::new(Vec::new());
        let on_retry = |delay, attempt| retries.lock().unwrap().push((delay, attempt));
        let on_attempt = |info: RequestAttemptInfo<'_>| {
            if let Err(error) = info.result {
                attempt_errors.lock().unwrap().push(error.to_string());
            }
        };
        let mut opts = ChatOptions::new(&cancel);
        opts.on_retry = Some(&on_retry);
        opts.on_attempt = Some(&on_attempt);

        request_openai_stream(&api_base, &opts)
            .await
            .expect("request should recover after overloaded responses");

        assert_eq!(server.await.unwrap(), 3);
        assert_eq!(
            attempt_errors.into_inner().unwrap(),
            vec!["server error 0: upstream error event: server_error"; 2]
        );
        assert_eq!(
            retries.into_inner().unwrap(),
            vec![(Duration::from_millis(500), 1), (Duration::from_secs(1), 2),]
        );
    }

    fn test_codex_tokens() -> codex::CodexTokens {
        codex::CodexTokens {
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_at: u64::MAX,
            account_id: Some("acct".into()),
            last_refresh: 0,
        }
    }

    async fn capture_codex_request(
        fast_mode: bool,
        supports_fast_mode: bool,
    ) -> (Value, String, Vec<u32>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, body) = read_http_request(&mut stream).await;
            assert_eq!(
                headers.lines().next(),
                Some("POST /codex/responses HTTP/1.1")
            );
            let body = serde_json::from_slice(&body).unwrap();
            let event = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{}}}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                event.len(),
                event
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            (body, headers)
        });

        let tokens = test_codex_tokens();
        let messages = [user_msg("hi")];
        let config = ModelConfig {
            supports_fast_mode: Some(supports_fast_mode),
            ..ModelConfig::default()
        };
        let cancel = CancellationToken::new();
        let attempts = std::sync::Mutex::new(Vec::new());
        {
            let on_attempt = |info: RequestAttemptInfo<'_>| {
                attempts.lock().unwrap().push(info.attempt);
            };
            let mut opts = ChatOptions::new(&cancel);
            opts.on_attempt = Some(&on_attempt);
            ProviderClient::new(crate::http_client())
                .chat(
                    ChatRequest {
                        provider: ChatProvider::codex(&tokens, None),
                        api_base: &format!("http://{addr}/codex"),
                        model: "gpt-test",
                        messages: &messages,
                        tools: &[],
                        effort: ReasoningEffort::Max,
                        config: &config,
                        cache: CacheConfig::default(),
                        response_format: None,
                        fast_mode,
                    },
                    &opts,
                )
                .await
                .unwrap();
        }
        let (body, headers) = server.await.unwrap();
        (
            body,
            headers,
            attempts.into_inner().expect("attempt callback mutex"),
        )
    }

    #[tokio::test]
    async fn codex_disconnect_retries_with_same_auth_and_body() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/codex", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (headers, body) = read_http_request(&mut stream).await;
                assert_eq!(
                    headers.lines().next(),
                    Some("POST /codex/responses HTTP/1.1")
                );
                assert!(headers
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("authorization: Bearer access")));
                assert!(headers
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("chatgpt-account-id: acct")));
                assert!(headers
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("x-codex-turn-state: turn")));
                bodies.push(body);
                let text = ["rejected", "recovered"][attempt];
                let mut body = format!(
                    "data: {}\n\n",
                    json!({"type": "response.output_text.delta", "delta": text})
                );
                if attempt == 1 {
                    body.push_str(
                        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{}}}\n\n",
                    );
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n{}",
                    body.len(), if attempt == 1 { "0\r\n\r\n" } else { "" }
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            assert_eq!(bodies[0], bodies[1]);
        });
        let tokens = test_codex_tokens();
        let cancel = CancellationToken::new();
        let opts = ChatOptions::new(&cancel);
        let response = ProviderClient::new(crate::http_client())
            .chat(
                ChatRequest {
                    provider: ChatProvider::codex(&tokens, Some("turn")),
                    api_base: &api_base,
                    model: "gpt-test",
                    messages: &[user_msg("hi")],
                    tools: &[],
                    effort: ReasoningEffort::Max,
                    config: &ModelConfig::default(),
                    cache: CacheConfig::default(),
                    response_format: None,
                    fast_mode: false,
                },
                &opts,
            )
            .await
            .unwrap();
        assert_eq!(response.content.as_deref(), Some("recovered"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn codex_http_request_normalizes_endpoint_and_emits_one_based_attempts() {
        let (body, _headers, attempts) = capture_codex_request(false, true).await;
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(attempts, vec![1]);
    }

    #[tokio::test]
    async fn codex_http_request_includes_fast_service_tier_and_routing_hint() {
        let (body, headers, _attempts) = capture_codex_request(true, true).await;
        assert_eq!(body["service_tier"], "priority");
        assert!(headers.lines().any(|line| {
            line.eq_ignore_ascii_case("x-codex-routing-hint: model=gpt-test;tier=priority")
        }));
    }

    #[tokio::test]
    async fn codex_http_request_omits_fast_tier_in_standard_mode() {
        let (body, headers, _attempts) = capture_codex_request(false, true).await;
        assert!(body.get("service_tier").is_none());
        assert!(headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("x-codex-routing-hint: model=gpt-test")));
    }

    #[tokio::test]
    async fn codex_http_request_filters_fast_tier_for_unsupported_model() {
        let (body, headers, _attempts) = capture_codex_request(true, false).await;
        assert!(body.get("service_tier").is_none());
        assert!(headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("x-codex-routing-hint: model=gpt-test")));
    }

    #[test]
    fn codex_request_headers_include_auth_originator_turn_state_and_session() {
        let tokens = test_codex_tokens();
        let headers =
            codex_request_headers(&tokens, Some("turn"), Some("session"), "gpt-test", None);

        assert_eq!(header_value(&headers, "Accept"), Some("text/event-stream"));
        assert_eq!(
            header_value(&headers, "Authorization"),
            Some("Bearer access")
        );
        assert_eq!(header_value(&headers, "ChatGPT-Account-ID"), Some("acct"));
        assert_eq!(header_value(&headers, "originator"), Some("smelt"));
        assert_eq!(header_value(&headers, "x-codex-turn-state"), Some("turn"));
        assert_eq!(header_value(&headers, "session-id"), Some("session"));
    }

    #[test]
    fn codex_request_headers_include_fast_routing_hint() {
        let tokens = test_codex_tokens();
        let headers = codex_request_headers(
            &tokens,
            None,
            None,
            "gpt-test",
            Some(codex::FAST_SERVICE_TIER),
        );

        assert_eq!(
            header_value(&headers, "x-codex-routing-hint"),
            Some("model=gpt-test;tier=priority")
        );
    }

    #[test]
    fn copilot_chat_completions_body_drops_local_reasoning_fields() {
        let body = copilot_body(
            WireApi::ChatCompletions,
            &[user_msg("hi")],
            &[],
            &chat_completions::Target::new(
                ProviderKind::Copilot,
                "http://local/chat/completions",
                "gpt-4.1",
            ),
            ReasoningEffort::High,
            &ModelConfig::default(),
            &CacheConfig::default(),
        );

        assert_eq!(body["model"], "gpt-4.1");
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn llama_cpp_uses_serving_context_for_aliases_and_prefers_model_ids() {
        let data = json!({"data": [
            {"id": "coder.gguf", "aliases": ["local", "coder"],
             "meta": {"n_ctx": 8192, "n_ctx_train": 131072}},
            {"id": "coder", "context_length": 32768},
            {"id": "unknown", "meta": {"n_ctx": 0, "n_ctx_train": 131072}}
        ]});
        assert_eq!(context_window_from_models(&data, "local"), Some(8192));
        assert_eq!(context_window_from_models(&data, "coder"), Some(32768));
        assert_eq!(context_window_from_models(&data, "unknown"), None);
    }

    #[test]
    fn context_window_from_models_entry_reads_common_provider_fields() {
        assert_eq!(
            context_window_from_models_entry(&json!({"max_model_len": 32768})),
            Some(32768)
        );
        assert_eq!(
            context_window_from_models_entry(&json!({"context_length": 256000})),
            Some(256000)
        );
        assert_eq!(
            context_window_from_models_entry(&json!({"context_window": 131072})),
            Some(131072)
        );
        assert_eq!(
            context_window_from_models_entry(&json!({"status": {"args": ["--ctx-size", "4096"]}})),
            Some(4096)
        );
        assert_eq!(context_window_from_models_entry(&json!({})), None);
    }

    #[test]
    fn models_entry_matches_id_or_display_name_case_insensitively() {
        assert!(models_entry_matches(
            &json!({"id": "kimi-for-coding", "display_name": "Kimi K2.6"}),
            "KIMI-FOR-CODING"
        ));
        assert!(models_entry_matches(
            &json!({"id": "backend-slug", "display_name": "Kimi K2.6"}),
            "kimi k2.6"
        ));
        assert!(!models_entry_matches(
            &json!({"id": "a", "display_name": "b"}),
            "c"
        ));
    }
}
