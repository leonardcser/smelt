use crate::auth::{codex, copilot, kimi_code};
use crate::{
    normalize_api_base, AuthKind, BackendKind, CacheConfig, ChatOptions, ChatProvider,
    ChatRequestOptions, ChatResponse, CopilotInitiator, ProviderClient, ProviderError,
    ProviderKind, ToolDefinition,
};
use protocol::log;
use protocol::{Message, ModelConfig, ReasoningEffort};
use reqwest::Client;

/// A configured model provider: its endpoint, credentials and backend,
/// ready to send authenticated chat requests.
#[derive(Clone)]
pub struct Provider {
    api_base: String,
    api_key: String,
    client: ProviderClient,
    backend: BackendKind,
    auth: Option<AuthKind>,
    model_config: ModelConfig,
    /// Sticky routing token for Codex: set from the first response, echoed on subsequent requests within the same turn.
    turn_state: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

struct ChatAuth {
    is_codex: bool,
    is_copilot: bool,
    request_api_key: String,
    codex_auth: Option<crate::codex::CodexTokens>,
    codex_401_retried: bool,
    copilot_auth: Option<crate::copilot::CopilotTokens>,
    copilot_401_retried: bool,
    copilot_initiator: CopilotInitiator,
    copilot_has_images: bool,
}

struct ChatAttempt<'a, 'opts> {
    messages: &'a [Message],
    tools: &'a [ToolDefinition],
    model: &'a str,
    effort: ReasoningEffort,
    request_opts: &'a ChatRequestOptions,
    opts: &'opts ChatOptions<'opts>,
    config: &'a ModelConfig,
    copilot_model: Option<&'a crate::copilot::CopilotModel>,
}

impl Provider {
    pub fn supports_mid_turn_reasoning_changes(&self) -> bool {
        self.backend.supports_mid_turn_reasoning_changes()
    }

    pub fn new(api_base: String, api_key: String, provider_type: &str, client: Client) -> Self {
        Self::reached_through(
            api_base,
            api_key,
            provider_type,
            ProviderClient::new(client),
        )
    }

    fn reached_through(
        api_base: String,
        api_key: String,
        provider_type: &str,
        client: ProviderClient,
    ) -> Self {
        let api_base = normalize_api_base(&api_base);
        let backend = BackendKind::from_config_and_url(provider_type, &api_base);
        let auth = backend.http().and_then(|kind| kind.descriptor().auth);
        Self {
            api_base,
            api_key,
            client,
            backend,
            auth,
            model_config: Default::default(),
            turn_state: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The provider that serves `model`, reached through `client`.
    pub fn for_model(model: &protocol::ModelTarget, client: &ProviderClient) -> Self {
        Self::reached_through(
            model.api_base.clone(),
            model.api_key.clone(),
            &model.provider_type,
            client.clone(),
        )
        .with_model_config(model.config.clone())
    }

    pub fn backend(&self) -> BackendKind {
        self.backend
    }

    pub fn reset_turn_state(&self) {
        *self.turn_state.lock().unwrap() = None;
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn model_config(&self) -> &ModelConfig {
        &self.model_config
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn with_transport(
        mut self,
        transport: Option<std::sync::Arc<dyn crate::ChatTransport>>,
    ) -> Self {
        self.client = self.client.with_transport(transport);
        self
    }

    pub fn with_model_config(mut self, config: ModelConfig) -> Self {
        self.model_config = config;
        self
    }

    pub fn tool_calling(&self) -> bool {
        self.model_config.tool_calling()
    }

    /// Whether this provider speaks the Anthropic wire format and accepts
    /// `cache_control` markers on system, tools, and message content.
    pub fn supports_anthropic_cache(&self) -> bool {
        self.backend
            .http()
            .is_some_and(|kind| kind.descriptor().anthropic_cache)
    }

    pub fn default_cache_config(&self, ttl_long: bool, session_id: Option<&str>) -> CacheConfig {
        CacheConfig {
            anthropic_markers: self.supports_anthropic_cache(),
            ttl_long,
            prompt_cache_key: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
        }
    }

    pub async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        effort: ReasoningEffort,
        request_opts: &ChatRequestOptions,
        opts: &ChatOptions<'_>,
    ) -> Result<ChatResponse, ProviderError> {
        let is_copilot = self.backend.http() == Some(ProviderKind::Copilot);
        let copilot_model = is_copilot.then(|| copilot::cached_model(model)).flatten();
        let config = self
            .resolve_model_config(model, copilot_model.as_ref())
            .await;
        let effort = self.resolve_reasoning_effort(effort, &config, model);
        let mut auth = self.prepare_chat_auth(messages).await?;

        loop {
            let attempt = ChatAttempt {
                messages,
                tools,
                model,
                effort: effort.clone(),
                request_opts,
                opts,
                config: &config,
                copilot_model: copilot_model.as_ref(),
            };
            let result = self.send_chat_attempt(attempt, &auth).await;

            match result {
                Err(ProviderError::Auth(_)) if self.refresh_after_auth_error(&mut auth).await? => {
                    continue;
                }
                Ok(response) => {
                    self.store_response_metadata(&response, &auth);
                    return Ok(response);
                }
                result => return result,
            }
        }
    }

    async fn prepare_chat_auth(&self, messages: &[Message]) -> Result<ChatAuth, ProviderError> {
        let is_codex = self.backend.http() == Some(ProviderKind::Codex);
        let is_copilot = self.backend.http() == Some(ProviderKind::Copilot);
        let codex_auth = if is_codex {
            Some(
                codex::ensure_access_token_full(self.client.http())
                    .await
                    .map_err(ProviderError::Auth)?,
            )
        } else {
            None
        };
        let copilot_auth = if is_copilot {
            Some(
                copilot::ensure_access_token_full(self.client.http())
                    .await
                    .map_err(ProviderError::Auth)?,
            )
        } else {
            None
        };
        let request_api_key = match self.auth {
            Some(AuthKind::KimiCodeOAuth) => kimi_code::access_token(self.client.http())
                .await
                .map_err(ProviderError::Auth)?,
            Some(AuthKind::ApiKey) | None => self.api_key.clone(),
        };
        let copilot_initiator = if is_copilot {
            match messages.last().map(|m| m.role) {
                Some(protocol::Role::User) | None => CopilotInitiator::User,
                _ => CopilotInitiator::Agent,
            }
        } else {
            CopilotInitiator::User
        };

        Ok(ChatAuth {
            is_codex,
            is_copilot,
            request_api_key,
            codex_auth,
            codex_401_retried: false,
            copilot_auth,
            copilot_401_retried: false,
            copilot_initiator,
            copilot_has_images: is_copilot && messages_have_images(messages),
        })
    }

    async fn send_chat_attempt(
        &self,
        attempt: ChatAttempt<'_, '_>,
        auth: &ChatAuth,
    ) -> Result<ChatResponse, ProviderError> {
        let kind = self.backend.http().ok_or_else(|| {
            ProviderError::InvalidResponse(
                "claude-code requires the subprocess agent backend".into(),
            )
        })?;
        let turn_state = self.turn_state.lock().unwrap().clone();
        let kimi_headers =
            (self.auth == Some(AuthKind::KimiCodeOAuth)).then(kimi_code::protocol_headers);
        let provider = match self.auth {
            Some(AuthKind::KimiCodeOAuth) => {
                let Some(headers) = kimi_headers.as_ref() else {
                    return Err(ProviderError::InvalidResponse(
                        "kimi-code headers are missing".to_string(),
                    ));
                };
                ChatProvider::kimi_code(&auth.request_api_key, headers)
            }
            Some(AuthKind::ApiKey) => ChatProvider::api_key(kind, &auth.request_api_key),
            None if auth.is_codex => {
                let Some(tokens) = auth.codex_auth.as_ref() else {
                    return Err(ProviderError::Auth(
                        "codex authentication is missing".to_string(),
                    ));
                };
                ChatProvider::codex(tokens, turn_state.as_deref())
            }
            None if auth.is_copilot => {
                let Some(tokens) = auth.copilot_auth.as_ref() else {
                    return Err(ProviderError::Auth(
                        "copilot authentication is missing".to_string(),
                    ));
                };
                ChatProvider::copilot(
                    tokens,
                    attempt.model,
                    attempt.copilot_model,
                    auth.copilot_initiator,
                    auth.copilot_has_images,
                )
            }
            None => ChatProvider::none(kind),
        };
        let request = crate::ChatRequest {
            provider,
            api_base: &self.api_base,
            model: attempt.model,
            messages: attempt.messages,
            tools: attempt.tools,
            effort: attempt.effort,
            config: attempt.config,
            cache: attempt.request_opts.cache.clone(),
            response_format: attempt.request_opts.response_format.clone(),
            fast_mode: attempt.request_opts.fast_mode,
        };

        self.client.chat(request, attempt.opts).await
    }

    async fn refresh_after_auth_error(&self, auth: &mut ChatAuth) -> Result<bool, ProviderError> {
        if auth.is_codex && !auth.codex_401_retried {
            auth.codex_401_retried = true;
            let Some(stale) = auth.codex_auth.as_ref() else {
                return Ok(false);
            };
            if let Ok(refreshed) =
                codex::refresh_tokens(self.client.http(), &stale.refresh_token).await
            {
                log::entry(
                    log::Level::Info,
                    "codex_401_recovery",
                    &serde_json::json!({ "account_id": refreshed.account_id }),
                );
                auth.codex_auth = Some(refreshed);
                return Ok(true);
            }
        }

        if auth.is_copilot && !auth.copilot_401_retried {
            auth.copilot_401_retried = true;
            let Some(stale) = auth.copilot_auth.as_ref() else {
                return Ok(false);
            };
            if let Ok(refreshed) =
                copilot::refresh_tokens(self.client.http(), &stale.refresh_token).await
            {
                log::entry(
                    log::Level::Info,
                    "copilot_401_recovery",
                    &serde_json::json!({ "expires_at": refreshed.expires_at }),
                );
                auth.copilot_auth = Some(refreshed);
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn store_response_metadata(&self, response: &ChatResponse, auth: &ChatAuth) {
        if !auth.is_codex {
            return;
        }
        if let Some(state) = response.metadata.codex_turn_state.as_deref() {
            let mut turn_state = self.turn_state.lock().unwrap();
            if turn_state.is_none() {
                *turn_state = Some(state.to_string());
            }
        }
    }

    async fn resolve_model_config(
        &self,
        model: &str,
        copilot_model: Option<&crate::copilot::CopilotModel>,
    ) -> ModelConfig {
        let mut config = self.model_config.clone();
        if config.max_tokens.is_some() {
            return config;
        }

        let copilot_output_tokens = if self.backend.http() == Some(ProviderKind::Copilot) {
            copilot_model
                .and_then(|m| m.max_output_tokens)
                .or_else(|| copilot::cached_output_tokens(model))
        } else {
            None
        };
        if let Some(tokens) = copilot_output_tokens {
            config.max_tokens = Some(tokens);
            return config;
        }

        if let Some(tokens) =
            crate::catalog::output_tokens(self.backend.as_config_str(), &self.api_base, model)
        {
            config.max_tokens = Some(tokens);
        }
        config
    }

    fn resolve_reasoning_effort(
        &self,
        requested: ReasoningEffort,
        config: &ModelConfig,
        model: &str,
    ) -> ReasoningEffort {
        let supports_reasoning = config.supports_reasoning.or_else(|| {
            crate::catalog::supports_reasoning(self.backend.as_config_str(), &self.api_base, model)
        });
        let effort = crate::effective_reasoning_effort(
            requested,
            self.backend.as_config_str(),
            supports_reasoning,
        );
        if self.backend.http() != Some(ProviderKind::Codex) {
            return effort;
        }
        let metadata = (effort == ReasoningEffort::Ultra)
            .then(|| codex::cached_model(model))
            .flatten();
        let supported = config
            .supported_reasoning_efforts
            .as_deref()
            .unwrap_or_else(|| {
                metadata.as_ref().map_or(&[], |model| {
                    model.catalog.supported_reasoning_efforts.as_slice()
                })
            });
        crate::codex::resolve_reasoning_effort(
            effort,
            supported,
            metadata
                .as_ref()
                .and_then(|model| model.multi_agent_reasoning_effort.as_ref()),
        )
    }

    /// The context window of `model`: the configured value, else what the
    /// HTTP provider reports, else the models.dev catalog. Agent backends
    /// report their own window through their process, which this layer does
    /// not run, so they fall through to the catalog.
    pub async fn fetch_context_window(&self, model: &str) -> Result<Option<u32>, String> {
        let provider_label = self.backend.as_config_str();
        if let Some(v) = self.model_config.context_window {
            log::entry(
                log::Level::Info,
                "fetch_context_window",
                &serde_json::json!({
                    "model": model,
                    "provider": provider_label,
                    "from_config": v,
                    "result": v,
                }),
            );
            return Ok(Some(v));
        }
        // Hit the provider's own `/v1/models` first - that's the
        // authoritative source. Fall through to the models.dev catalog
        // if it doesn't expose a window field.
        let http_error = |error: reqwest::Error| error.without_url().to_string();
        let from_provider = match self.backend {
            BackendKind::Agent(_) => None,
            BackendKind::Http(kind) => match kind {
                ProviderKind::OpenAiCompatible => self
                    .client
                    .fetch_context_window_openai_compatible(&self.api_base, &self.api_key, model)
                    .await
                    .map_err(http_error)?,
                ProviderKind::OpenAi => None,
                ProviderKind::Codex => codex::cached_context_window(model),
                ProviderKind::KimiCode => match kimi_code::cached_context_window(model) {
                    Some(v) => Some(v),
                    None => kimi_code::fetch_model_info(self.client.http())
                        .await
                        .map_err(|_| "Kimi Code model discovery failed".to_owned())?
                        .into_iter()
                        .find(|info| info.matches_name(model))
                        .and_then(|info| info.context_length),
                },
                ProviderKind::Anthropic => self
                    .client
                    .fetch_context_window_anthropic(&self.api_base, &self.api_key, model)
                    .await
                    .map_err(http_error)?,
                ProviderKind::AnthropicCompatible => {
                    match self
                        .client
                        .fetch_context_window_anthropic(&self.api_base, &self.api_key, model)
                        .await
                    {
                        Ok(Some(v)) => Some(v),
                        primary => match self
                            .client
                            .fetch_context_window_openai_compatible(
                                &self.api_base,
                                &self.api_key,
                                model,
                            )
                            .await
                            .map_err(http_error)?
                        {
                            Some(value) => Some(value),
                            None => primary.map_err(http_error)?,
                        },
                    }
                }
                ProviderKind::Copilot => copilot::cached_context_window(model),
            },
        };
        let result = from_provider
            .or_else(|| crate::catalog::context_window(provider_label, &self.api_base, model));
        log::entry(
            log::Level::Info,
            "fetch_context_window",
            &serde_json::json!({
                "model": model,
                "provider": provider_label,
                "from_provider": from_provider,
                "result": result,
            }),
        );
        Ok(result)
    }
}

fn messages_have_images(messages: &[Message]) -> bool {
    messages.iter().any(|m| match m.role {
        protocol::Role::User | protocol::Role::Tool => {
            m.content.as_ref().is_some_and(|c| c.image_count() > 0)
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{context_window_from_models_entry, models_entry_matches};
    use crate::error::{
        backoff_delay, format_epoch_local, format_rate_limit, json_as_u64, parse_resets_at,
        parse_retry_from_body,
    };
    use crate::{
        api_key_auth, quota_exceeded_message, retry_delay_for, sanitize_tool_call_arguments,
        unix_now, AgentKind, ApiKeyAuth, CancellationToken, WireApi,
    };
    use protocol::{Content, Role};
    use serde_json::json;
    use std::time::Duration;

    fn http_kind(provider_type: &str) -> ProviderKind {
        BackendKind::from_config(provider_type).http().unwrap()
    }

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

    #[test]
    fn for_model_uses_the_complete_target() {
        let target = protocol::ModelTarget {
            model: "m".into(),
            api_base: "https://target.example/v1/".into(),
            api_key: "target-key".into(),
            provider_type: "openai".into(),
            provider: "openai".into(),
            config: ModelConfig {
                temperature: Some(0.9),
                top_k: Some(7),
                tool_calling: Some(false),
                ..Default::default()
            },
            agent: None,
        };
        let provider = Provider::for_model(&target, &ProviderClient::new(http_client()));

        assert_eq!(provider.api_base(), "https://target.example/v1");
        assert_eq!(provider.api_key(), "target-key");
        assert_eq!(provider.model_config(), &target.config);
        assert!(!provider.tool_calling());
    }

    #[test]
    fn reasoning_aliases_are_resolved_only_for_codex_requests() {
        let config = ModelConfig {
            supports_reasoning: Some(true),
            supported_reasoning_efforts: Some(vec![
                ReasoningEffort::High,
                ReasoningEffort::Max,
                ReasoningEffort::Ultra,
            ]),
            ..Default::default()
        };
        for (kind, requested, expected) in [
            (ProviderKind::Codex, "persistent", "disabled"),
            (ProviderKind::Codex, "ultra", "max"),
            (ProviderKind::Codex, "high", "high"),
            (ProviderKind::Codex, "future", "future"),
            (ProviderKind::OpenAi, "persistent", "persistent"),
            (ProviderKind::OpenAi, "ultra", "ultra"),
        ] {
            let provider = Provider::new(
                "http://localhost/v1".into(),
                String::new(),
                kind.as_config_str(),
                http_client(),
            );
            let effort = provider.resolve_reasoning_effort(
                ReasoningEffort::parse(requested).unwrap(),
                &config,
                "test-codex-aliases",
            );
            let request = crate::ChatRequest {
                provider: ChatProvider::none(kind),
                api_base: provider.api_base(),
                model: "test-codex-aliases",
                messages: &[],
                tools: &[],
                effort,
                config: &config,
                cache: CacheConfig::default(),
                response_format: None,
                fast_mode: false,
            }
            .prepare(true)
            .unwrap();
            assert_eq!(
                request.body["reasoning"],
                json!({"effort": expected, "summary": "auto"})
            );
            assert_eq!(
                request.body["include"],
                json!(["reasoning.encrypted_content"])
            );

            let disabled = ModelConfig {
                supports_reasoning: Some(false),
                ..config.clone()
            };
            assert_eq!(
                provider.resolve_reasoning_effort(
                    ReasoningEffort::parse(requested).unwrap(),
                    &disabled,
                    "test-codex-aliases"
                ),
                ReasoningEffort::Off,
            );
        }
    }

    #[test]
    fn kimi_code_api_base_uses_anthropic_messages_wire_even_for_old_configs() {
        let provider = Provider::new(
            crate::kimi_code::API_BASE.to_string(),
            "token".to_string(),
            "openai-compatible",
            crate::http_client(),
        );

        assert_eq!(provider.backend, BackendKind::Http(ProviderKind::KimiCode));
        assert_eq!(
            provider.backend.http().unwrap().wire_api(),
            WireApi::AnthropicMessages
        );
    }

    #[test]
    fn kimi_code_defers_mid_turn_reasoning_changes() {
        let kimi = Provider::new(
            crate::kimi_code::API_BASE.to_string(),
            "token".to_string(),
            "kimi-code",
            crate::http_client(),
        );
        let openai = Provider::new(
            "https://api.openai.com/v1".to_string(),
            "token".to_string(),
            "openai",
            crate::http_client(),
        );

        assert!(!kimi.supports_mid_turn_reasoning_changes());
        assert!(openai.supports_mid_turn_reasoning_changes());
    }

    // ---- api_key_auth ----

    #[test]
    fn api_key_auth_uses_bearer_for_kimi_code_oauth_tokens() {
        assert_eq!(
            api_key_auth(ProviderKind::KimiCode, "token"),
            Some(ApiKeyAuth::Bearer)
        );
    }

    #[test]
    fn api_key_auth_keeps_x_api_key_for_anthropic_wire_providers() {
        assert_eq!(
            api_key_auth(ProviderKind::Anthropic, "key"),
            Some(ApiKeyAuth::XApiKey)
        );
        assert_eq!(
            api_key_auth(ProviderKind::AnthropicCompatible, "key"),
            Some(ApiKeyAuth::XApiKey)
        );
    }

    #[test]
    fn api_key_auth_uses_bearer_for_openai_family_keys() {
        assert_eq!(
            api_key_auth(ProviderKind::OpenAiCompatible, "key"),
            Some(ApiKeyAuth::Bearer)
        );
        assert_eq!(
            api_key_auth(ProviderKind::OpenAi, "key"),
            Some(ApiKeyAuth::Bearer)
        );
    }

    #[test]
    fn api_key_auth_returns_none_without_key_or_for_managed_auth_providers() {
        assert_eq!(api_key_auth(ProviderKind::OpenAiCompatible, ""), None);
        assert_eq!(api_key_auth(ProviderKind::Codex, "key"), None);
        assert_eq!(api_key_auth(ProviderKind::Copilot, "key"), None);
    }

    #[test]
    fn provider_normalizes_endpoint_shaped_api_base() {
        let provider = Provider::new(
            "https://api.cerebras.ai/v1/chat/completions".to_string(),
            "token".to_string(),
            "openai-compatible",
            crate::http_client(),
        );

        assert_eq!(provider.api_base(), "https://api.cerebras.ai/v1");
    }

    // ---- json_as_u64 ----

    #[test]
    fn json_as_u64_rejects_negative_i64() {
        assert_eq!(json_as_u64(&json!(-1)), None);
    }

    #[test]
    fn json_as_u64_returns_none_for_non_numeric() {
        assert_eq!(json_as_u64(&json!("nope")), None);
        assert_eq!(json_as_u64(&json!(null)), None);
    }

    // ---- parse_retry_from_body ----

    #[test]
    fn parse_retry_from_body_seconds_default_unit() {
        let d = parse_retry_from_body("you exceeded quota, try again in 5 seconds").unwrap();
        assert_eq!(d, Duration::from_secs(5));
    }

    #[test]
    fn parse_retry_from_body_ms_unit_uses_milliseconds() {
        let d = parse_retry_from_body("try again in 250ms please").unwrap();
        assert_eq!(d, Duration::from_millis(250));
    }

    #[test]
    fn parse_retry_from_body_fractional_seconds() {
        let d = parse_retry_from_body("try again in 1.5s").unwrap();
        assert!((d.as_secs_f64() - 1.5).abs() < 1e-6);
    }

    #[test]
    fn parse_retry_from_body_returns_none_when_phrase_absent() {
        assert_eq!(parse_retry_from_body("rate limited"), None);
    }

    #[test]
    fn parse_retry_from_body_returns_none_when_no_number_follows() {
        assert_eq!(parse_retry_from_body("try again in soon"), None);
    }

    #[test]
    fn parse_retry_from_body_case_insensitive() {
        assert!(parse_retry_from_body("TRY AGAIN IN 3 SECONDS").is_some());
    }

    // ---- parse_resets_at ----

    #[test]
    fn parse_resets_at_extracts_from_error_object() {
        let body = r#"{"error": {"resets_at": 1700000000}}"#;
        assert_eq!(parse_resets_at(body), Some(1700000000));
    }

    #[test]
    fn parse_resets_at_returns_none_for_invalid_json() {
        assert_eq!(parse_resets_at("not json"), None);
    }

    #[test]
    fn parse_resets_at_returns_none_when_field_absent() {
        assert_eq!(parse_resets_at(r#"{"error": {}}"#), None);
    }

    // ---- ProviderError::from_http ----

    #[test]
    fn from_http_400_is_invalid_response() {
        let err = ProviderError::from_http(400, "bad".into(), None);
        assert!(matches!(err, ProviderError::InvalidResponse(_)));
    }

    #[test]
    fn from_http_401_and_403_are_auth() {
        assert!(matches!(
            ProviderError::from_http(401, "no".into(), None),
            ProviderError::Auth(_)
        ));
        assert!(matches!(
            ProviderError::from_http(403, "no".into(), None),
            ProviderError::Auth(_)
        ));
    }

    #[test]
    fn from_http_404_is_not_found() {
        assert!(matches!(
            ProviderError::from_http(404, "gone".into(), None),
            ProviderError::NotFound(_)
        ));
    }

    #[test]
    fn from_http_500_is_server() {
        match ProviderError::from_http(500, "boom".into(), None) {
            ProviderError::Server { status, body } => {
                assert_eq!(status, 500);
                assert_eq!(body, "boom");
            }
            e => panic!("expected Server, got {e:?}"),
        }
    }

    #[test]
    fn from_http_429_is_rate_limited_with_resets_from_body() {
        let body = r#"{"error":{"resets_at": 999}}"#;
        match ProviderError::from_http(429, body.into(), None) {
            ProviderError::RateLimited { resets_at } => assert_eq!(resets_at, Some(999)),
            e => panic!("expected RateLimited, got {e:?}"),
        }
    }

    #[test]
    fn from_http_429_falls_back_to_retry_after_when_body_lacks_resets() {
        match ProviderError::from_http_at(
            429,
            "no body".into(),
            Some(Duration::from_secs(10)),
            1_000,
        ) {
            ProviderError::RateLimited { resets_at } => assert_eq!(resets_at, Some(1_010)),
            e => panic!("expected RateLimited with resets_at, got {e:?}"),
        }
    }

    #[test]
    fn from_http_quota_strings_promote_to_quota_exceeded_regardless_of_status() {
        let cases = [
            (500, "insufficient_quota"),
            (500, "billing_not_active"),
            (500, "your credit balance is too low"),
            (429, "monthly quota exhausted"),
            (429, "usage_limit_reached"),
        ];
        for (code, body) in cases {
            let err = ProviderError::from_http(code, body.into(), None);
            assert!(
                matches!(err, ProviderError::QuotaExceeded { .. }),
                "expected QuotaExceeded for ({code}, {body:?})"
            );
            assert_eq!(err.to_string(), quota_exceeded_message());
        }
    }

    #[test]
    fn from_http_quota_429_preserves_retry_after() {
        match ProviderError::from_http_at(
            429,
            "usage_limit_reached".into(),
            Some(Duration::from_secs(30)),
            1_000,
        ) {
            ProviderError::QuotaExceeded { resets_at, .. } => assert_eq!(resets_at, Some(1_030)),
            e => panic!("expected QuotaExceeded with resets_at, got {e:?}"),
        }
    }

    #[test]
    fn from_http_429_rate_exceeded_without_retry_time_is_rate_limited() {
        let err = ProviderError::from_http(429, "request rate exceeded".into(), None);
        assert!(matches!(
            err,
            ProviderError::RateLimited { resets_at: None }
        ));
        assert_eq!(err.to_string(), "rate limited");
    }

    #[test]
    fn from_http_429_long_retry_after_stays_rate_limited() {
        let err = ProviderError::from_http(
            429,
            "request rate exceeded".into(),
            Some(Duration::from_secs(60 * 60)),
        );
        assert!(matches!(
            err,
            ProviderError::RateLimited { resets_at: Some(_) }
        ));
    }

    #[test]
    fn retry_delay_for_rate_limit_waits_for_short_reset_or_backs_off() {
        let now = unix_now();
        let short = ProviderError::RateLimited {
            resets_at: Some(now + 60),
        };
        assert!(retry_delay_for(&short, 0, None, now).is_some());

        let long = ProviderError::RateLimited {
            resets_at: Some(now + 60 * 60),
        };
        assert_eq!(retry_delay_for(&long, 0, None, now), None);

        let missing = ProviderError::RateLimited { resets_at: None };
        assert_eq!(
            retry_delay_for(&missing, 0, None, now),
            Some(backoff_delay(0))
        );
    }

    #[test]
    fn from_http_client_errors_that_repeat_are_not_retried() {
        for code in [400, 413, 422] {
            let err = ProviderError::from_http(code, "too large".into(), None);
            assert_eq!(retry_delay_for(&err, 0, None, 0), None, "{code}");
        }
        for code in [408, 409, 425, 500, 503] {
            let err = ProviderError::from_http(code, "later".into(), None);
            assert!(retry_delay_for(&err, 0, None, 0).is_some(), "{code}");
        }
    }

    // ---- format_rate_limit ----

    #[test]
    fn format_rate_limit_without_resets_returns_plain_message() {
        assert_eq!(format_rate_limit(&None), "rate limited");
    }

    #[test]
    fn format_rate_limit_with_resets_includes_try_again_phrase() {
        let msg = format_rate_limit(&Some(1_700_000_000));
        assert!(msg.starts_with("rate limited"));
        assert!(msg.contains("try again at"));
    }

    // ---- format_epoch_local ----

    #[test]
    fn format_epoch_local_produces_month_day_year_time_ampm() {
        let s = format_epoch_local(1_700_000_000);
        // Loose checks (depends on local TZ): contains a month abbreviation, a year, and AM/PM.
        let has_month = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .iter()
        .any(|m| s.contains(m));
        assert!(has_month, "{s}");
        assert!(s.contains("2023"));
        assert!(s.contains("AM") || s.contains("PM"));
    }

    // ---- backoff_delay ----

    #[test]
    fn backoff_delay_doubles_each_attempt() {
        assert_eq!(backoff_delay(0), Duration::from_millis(500));
        assert_eq!(backoff_delay(1), Duration::from_millis(1000));
        assert_eq!(backoff_delay(2), Duration::from_millis(2000));
        assert_eq!(backoff_delay(3), Duration::from_millis(4000));
    }

    // ---- ProviderKind ----

    #[test]
    fn provider_kind_from_config_recognizes_known_types() {
        assert_eq!(http_kind("openai"), ProviderKind::OpenAi);
        assert_eq!(http_kind("codex"), ProviderKind::Codex);
        assert_eq!(http_kind("anthropic"), ProviderKind::Anthropic);
        assert_eq!(
            http_kind("anthropic-compatible"),
            ProviderKind::AnthropicCompatible
        );
        assert_eq!(http_kind("copilot"), ProviderKind::Copilot);
        assert_eq!(http_kind("github-copilot"), ProviderKind::Copilot);
        assert_eq!(http_kind("kimi-code"), ProviderKind::KimiCode);
    }

    #[test]
    fn provider_kind_from_config_unknown_defaults_to_openai_compatible() {
        assert_eq!(http_kind("gibberish"), ProviderKind::OpenAiCompatible);
        assert_eq!(http_kind(""), ProviderKind::OpenAiCompatible);
    }

    #[test]
    fn provider_kind_detect_from_url_matches_host_substrings() {
        assert_eq!(
            ProviderKind::detect_from_url("https://api.kimi.com/coding"),
            ProviderKind::KimiCode
        );
        assert_eq!(
            ProviderKind::detect_from_url("https://api.anthropic.com"),
            ProviderKind::Anthropic
        );
        assert_eq!(
            ProviderKind::detect_from_url("https://api.openai.com/v1"),
            ProviderKind::OpenAi
        );
        assert_eq!(
            ProviderKind::detect_from_url("https://chatgpt.com/backend"),
            ProviderKind::Codex
        );
        assert_eq!(
            ProviderKind::detect_from_url("https://api.githubcopilot.com"),
            ProviderKind::Copilot
        );
        assert_eq!(
            ProviderKind::detect_from_url("https://local.host"),
            ProviderKind::OpenAiCompatible
        );
    }

    #[test]
    fn provider_kind_as_config_str_round_trips() {
        for k in [
            ProviderKind::OpenAi,
            ProviderKind::Codex,
            ProviderKind::Anthropic,
            ProviderKind::AnthropicCompatible,
            ProviderKind::KimiCode,
            ProviderKind::Copilot,
            ProviderKind::OpenAiCompatible,
        ] {
            let s = k.as_config_str();
            assert_eq!(http_kind(s), k);
        }
    }

    // ---- sanitize_tool_call_arguments ----

    #[test]
    fn sanitize_replaces_invalid_argument_string_with_empty_object_string() {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "tool_calls".into(),
            json!([{"function": {"arguments": "not json"}}]),
        );
        sanitize_tool_call_arguments(&mut obj);
        assert_eq!(obj["tool_calls"][0]["function"]["arguments"], "{}");
    }

    #[test]
    fn sanitize_keeps_valid_argument_strings() {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "tool_calls".into(),
            json!([{"function": {"arguments": "{\"a\":1}"}}]),
        );
        sanitize_tool_call_arguments(&mut obj);
        assert_eq!(obj["tool_calls"][0]["function"]["arguments"], "{\"a\":1}");
    }

    #[test]
    fn sanitize_ignores_arguments_that_are_not_strings() {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "tool_calls".into(),
            json!([{"function": {"arguments": {"a": 1}}}]),
        );
        sanitize_tool_call_arguments(&mut obj);
        // Non-string arguments are left untouched.
        assert!(obj["tool_calls"][0]["function"]["arguments"].is_object());
    }

    // ---- messages_have_images ----

    #[test]
    fn messages_have_images_returns_false_when_only_text() {
        assert!(!messages_have_images(&[user_msg("hi")]));
    }

    #[test]
    fn messages_have_images_returns_true_when_user_has_image_part() {
        let m = Message {
            role: Role::User,
            content: Some(Content::Parts(vec![protocol::ContentPart::ImageUrl {
                url: "x".into(),
                label: None,
            }])),
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        assert!(messages_have_images(&[m]));
    }

    #[test]
    fn messages_have_images_ignores_assistant_and_system_roles() {
        let m = Message {
            role: Role::Assistant,
            content: Some(Content::Parts(vec![protocol::ContentPart::ImageUrl {
                url: "x".into(),
                label: None,
            }])),
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        assert!(!messages_have_images(&[m]));
    }

    // ---- Provider basics ----

    fn http_client() -> Client {
        crate::http_client()
    }

    #[test]
    fn provider_new_strips_trailing_slashes_from_api_base() {
        let p = Provider::new("https://x/".into(), "k".into(), "openai", http_client());
        assert_eq!(p.api_base, "https://x");
    }

    #[tokio::test]
    async fn native_backend_has_no_http_provider_or_wire_capabilities() {
        let provider = Provider::new(
            "http://127.0.0.1:1".into(),
            String::new(),
            "claude-code",
            http_client(),
        );
        assert_eq!(provider.backend, BackendKind::Agent(AgentKind::ClaudeCode));
        assert!(provider.auth.is_none());
        assert!(!provider.supports_anthropic_cache());
        assert!(!provider.supports_mid_turn_reasoning_changes());
        let cancel = CancellationToken::new();
        let error = provider
            .chat(
                &[],
                &[],
                "sonnet",
                ReasoningEffort::Off,
                &ChatRequestOptions::default(),
                &ChatOptions::new(&cancel),
            )
            .await
            .err()
            .expect("native backend must reject HTTP chat");
        assert!(error.to_string().contains("subprocess agent backend"));
    }

    #[test]
    fn provider_new_resolves_kind_from_provider_type() {
        let p = Provider::new("https://x".into(), "k".into(), "anthropic", http_client());
        assert_eq!(p.backend, BackendKind::Http(ProviderKind::Anthropic));
    }

    #[test]
    fn provider_with_model_config_overrides_default() {
        let cfg = ModelConfig {
            tool_calling: Some(false),
            ..Default::default()
        };
        let p = Provider::new("".into(), "".into(), "openai", http_client()).with_model_config(cfg);
        assert!(!p.tool_calling());
    }

    #[tokio::test]
    async fn context_window_discovery_handles_known_unknown_and_unsupported_metadata() {
        for provider_type in ["anthropic", "openai-compatible"] {
            for (status, body, expected) in [
                (
                    "200 OK",
                    r#"{"max_input_tokens":32768,"data":[{"id":"test-model","max_model_len":32768}]}"#,
                    Some(32_768),
                ),
                ("200 OK", r#"{"data":[{"id":"test-model"}]}"#, None),
                (
                    "200 OK",
                    r#"{"data":[{"id":"other-model","max_model_len":65536}]}"#,
                    None,
                ),
                ("404 Not Found", "", None),
                ("405 Method Not Allowed", "", None),
            ] {
                let (api_base, server) =
                    smelt_test_support::http::spawn_http_response(status, body).await;
                let provider = Provider::new(
                    format!("{api_base}/v1"),
                    "test-key".into(),
                    provider_type,
                    http_client(),
                );

                assert_eq!(
                    provider.fetch_context_window("test-model").await.unwrap(),
                    expected,
                    "{provider_type}: {status}"
                );
                let request = server.await.unwrap().to_ascii_lowercase();
                if provider_type == "anthropic" {
                    assert!(request.starts_with("get /v1/models/test-model "));
                    assert!(request.contains("x-api-key: test-key"));
                    assert!(request.contains("anthropic-version: 2023-06-01"));
                } else {
                    assert!(request.starts_with("get /v1/models "));
                    assert!(request.contains("authorization: bearer test-key"));
                }
            }
        }
    }

    #[tokio::test]
    async fn context_window_discovery_reports_http_and_json_errors_without_secrets() {
        for provider_type in ["anthropic", "openai-compatible"] {
            for status in ["401 Unauthorized", "503 Service Unavailable", "200 OK"] {
                let (api_base, server) =
                    smelt_test_support::http::spawn_http_response(status, "private-response-body")
                        .await;
                let provider = Provider::new(
                    format!("{api_base}/private-endpoint-token/v1"),
                    "private-api-key".into(),
                    provider_type,
                    http_client(),
                );

                let error = provider
                    .fetch_context_window("test-model")
                    .await
                    .unwrap_err();
                assert!(!error.contains(&api_base));
                assert!(!error.contains("private-"));
                assert!(!error.is_empty());
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn context_window_discovery_reports_timeouts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        for provider_type in ["anthropic", "openai-compatible"] {
            let provider = Provider::new(
                api_base.clone(),
                String::new(),
                provider_type,
                crate::http_client_builder()
                    .timeout(Duration::from_millis(50))
                    .build()
                    .unwrap(),
            );

            let error = provider
                .fetch_context_window("test-model")
                .await
                .unwrap_err();
            assert!(!error.contains(&api_base));
        }
    }

    #[tokio::test]
    async fn configured_context_window_bypasses_discovery() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        for provider_type in ["anthropic", "anthropic-compatible", "openai-compatible"] {
            let provider = Provider::new(
                api_base.clone(),
                String::new(),
                provider_type,
                crate::http_client_builder()
                    .timeout(Duration::from_millis(50))
                    .build()
                    .unwrap(),
            )
            .with_model_config(ModelConfig {
                context_window: Some(16_384),
                ..Default::default()
            });

            assert_eq!(
                provider.fetch_context_window("test-model").await,
                Ok(Some(16_384))
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    // ---- context_window_from_models_entry ----

    #[test]
    fn context_window_prefers_max_model_len() {
        let entry = serde_json::json!({"max_model_len": 32768, "context_length": 8192});
        assert_eq!(context_window_from_models_entry(&entry), Some(32768));
    }

    #[test]
    fn context_window_falls_back_to_context_length() {
        let entry = serde_json::json!({"context_length": 256000});
        assert_eq!(context_window_from_models_entry(&entry), Some(256_000));
    }

    #[test]
    fn context_window_falls_back_to_context_window_field() {
        let entry = serde_json::json!({"context_window": 131072});
        assert_eq!(context_window_from_models_entry(&entry), Some(131_072));
    }

    #[test]
    fn context_window_parses_llama_cpp_ctx_size_arg() {
        let entry =
            serde_json::json!({"status": {"args": ["--port", "8080", "--ctx-size", "4096"]}});
        assert_eq!(context_window_from_models_entry(&entry), Some(4096));
    }

    #[test]
    fn context_window_returns_none_when_no_known_fields_present() {
        let entry = serde_json::json!({"id": "m"});
        assert_eq!(context_window_from_models_entry(&entry), None);
    }

    // ---- models_entry_matches ----

    #[test]
    fn models_entry_matches_by_id_case_insensitive() {
        let entry = serde_json::json!({"id": "Kimi-for-Coding"});
        assert!(models_entry_matches(&entry, "kimi-for-coding"));
    }

    #[test]
    fn models_entry_matches_by_display_name_when_id_differs() {
        let entry = serde_json::json!({"id": "kimi-for-coding", "display_name": "Kimi-k2.6", "context_length": 262144});
        assert!(models_entry_matches(&entry, "kimi-k2.6"));
        assert_eq!(context_window_from_models_entry(&entry), Some(262_144));
    }

    #[test]
    fn models_entry_matches_returns_false_when_neither_field_matches() {
        let entry = serde_json::json!({"id": "a", "display_name": "B"});
        assert!(!models_entry_matches(&entry, "c"));
    }

    #[test]
    fn provider_reset_turn_state_clears_to_none() {
        let p = Provider::new("".into(), "".into(), "codex", http_client());
        *p.turn_state.lock().unwrap() = Some("abc".into());
        p.reset_turn_state();
        assert!(p.turn_state.lock().unwrap().is_none());
    }

    // ---- ToolDefinition serialization ----

    // ---- ParsedResponse::into_response ----
}
