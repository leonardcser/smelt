//! GitHub Copilot: device-code sign-in, the account's models, and which wire
//! API and headers each request uses.

use crate::auth::{Account, AccountError, AuthProvider, LoginProgress, OAuthProvider};
use crate::WireApi;
use protocol::log;
use serde::{Deserialize, Serialize};
use std::time::Duration;

// VS Code Copilot Chat OAuth client ID, stored base64-encoded to avoid casual grep matches.
const CLIENT_ID_B64: &str = "SXYxLmI1MDdhMDhjODdlY2ZlOTg=";

const GITHUB_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const GITHUB_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
pub(crate) const COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
pub const DEFAULT_COPILOT_API_BASE: &str = "https://api.individual.githubcopilot.com";

pub(crate) const EDITOR_VERSION: &str = "vscode/1.107.0";
pub(crate) const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.35.0";
pub(crate) const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.35.0";
pub(crate) const COPILOT_INTEGRATION_ID: &str = "vscode-chat";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopilotTokens {
    pub refresh_token: String,
    pub access_token: String,
    pub expires_at: u64,
    pub api_base: String,
    #[serde(default)]
    pub last_refresh: u64,
}

/// Copilot accounts, whose access tokens come from `token_url`.
pub(crate) struct Copilot {
    token_url: String,
}

impl Copilot {
    pub(crate) fn new(token_url: String) -> Self {
        Self { token_url }
    }

    pub(crate) fn account() -> Account<Self> {
        Account::new(Self::new(COPILOT_TOKEN_URL.into()))
    }
}

impl OAuthProvider for Copilot {
    const KIND: AuthProvider = AuthProvider::Copilot;
    const TOKENS_ENV: &'static str = "SMELT_COPILOT_TOKENS";
    const SIGNED_OUT: &'static str = "not logged in to GitHub Copilot; run `smelt auth` first";

    type Tokens = CopilotTokens;
    type Model = CopilotModel;

    fn expires_at(tokens: &CopilotTokens) -> u64 {
        tokens.expires_at
    }

    fn identity(tokens: &CopilotTokens) -> (&'static str, &str) {
        ("refresh_token", &tokens.refresh_token)
    }

    async fn refresh(
        &self,
        client: &reqwest::Client,
        stale: &CopilotTokens,
        _stored: &CopilotTokens,
        now: fn() -> u64,
    ) -> Result<CopilotTokens, AccountError> {
        fetch_tokens(client, &stale.refresh_token, &self.token_url, now)
            .await
            .map_err(AccountError::Retryable)
    }

    async fn fetch_models(
        &self,
        client: &reqwest::Client,
        tokens: &CopilotTokens,
    ) -> Result<Vec<CopilotModel>, AccountError> {
        fetch_available_models(client, tokens)
            .await
            .map_err(AccountError::Retryable)
    }

    /// A cache without any policy state predates it and is fetched again.
    fn usable_models(models: Vec<CopilotModel>) -> Vec<CopilotModel> {
        if models.iter().all(|model| model.policy_state.is_none()) {
            return Vec::new();
        }
        models
            .into_iter()
            .filter(|model| model.policy_state.as_deref() != Some("disabled"))
            .collect()
    }
}

pub(crate) async fn login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<(), String> {
    let account = Copilot::account();
    let github_token = device_code_login(client, progress).await?;
    (progress.on_message)("Fetching Copilot token…");
    let tokens = fetch_tokens(
        client,
        &github_token,
        &account.provider.token_url,
        account.now,
    )
    .await?;
    account.save(&tokens).map_err(|error| error.to_string())?;

    (progress.on_message)("Fetching Copilot models…");
    match fetch_available_models(client, &tokens).await {
        Ok(models) if !models.is_empty() => {
            (progress.on_message)(&format!("Fetched {} Copilot models", models.len()));
            account.cache_models(&tokens, &models);
        }
        Ok(_) => {}
        Err(error) => log::entry(
            log::Level::Warn,
            "copilot_fetch_models_failed",
            &serde_json::json!({ "error": error }),
        ),
    }
    Ok(())
}

pub(crate) fn cached_model(model: &str) -> Option<CopilotModel> {
    Copilot::account()
        .cached_models()
        .into_iter()
        .find(|info| info.id == model)
}

pub(crate) fn client_id() -> String {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(CLIENT_ID_B64)
        .expect("hard-coded client ID must decode");
    String::from_utf8(bytes).expect("client ID must be UTF-8")
}

/// Extract the Copilot API base URL from the `proxy-ep=` claim in a Copilot token.
pub(crate) fn base_url_from_token(token: &str) -> Option<String> {
    let proxy_host = token
        .split(';')
        .find_map(|kv| kv.strip_prefix("proxy-ep="))?;
    let api_host = proxy_host.strip_prefix("proxy.").unwrap_or(proxy_host);
    Some(format!("https://api.{api_host}"))
}

pub(crate) fn base_headers() -> [(&'static str, &'static str); 4] {
    [
        ("User-Agent", COPILOT_USER_AGENT),
        ("Editor-Version", EDITOR_VERSION),
        ("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION),
        ("Copilot-Integration-Id", COPILOT_INTEGRATION_ID),
    ]
}

pub(crate) fn select_wire_api(model: &str, metadata: Option<&CopilotModel>) -> WireApi {
    if metadata.is_some_and(model_is_anthropic) {
        return WireApi::AnthropicMessages;
    }
    let model_lower = model.to_ascii_lowercase();
    if model_lower.starts_with("claude-") {
        return WireApi::AnthropicMessages;
    }
    if model_needs_responses(&model_lower, metadata) {
        return WireApi::OpenAiResponses;
    }
    WireApi::ChatCompletions
}

fn model_is_anthropic(model: &CopilotModel) -> bool {
    model
        .vendor
        .as_deref()
        .is_some_and(|vendor| vendor.eq_ignore_ascii_case("anthropic"))
        || model
            .family
            .as_deref()
            .is_some_and(|family| family.eq_ignore_ascii_case("claude"))
        || model.id.starts_with("claude-")
}

fn model_needs_responses(model: &str, metadata: Option<&CopilotModel>) -> bool {
    let id = metadata.map_or(model, |m| m.id.as_str());
    id.starts_with("gpt-5") || id.starts_with("oswe") || id.contains("codex")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GitHubPollDecision {
    Authorized(String),
    Pending,
    SlowDown { interval_ms: u64 },
    Failed(String),
}

pub(crate) fn github_poll_decision(
    data: &serde_json::Value,
    current_interval_ms: u64,
) -> GitHubPollDecision {
    if let Some(token) = data.get("access_token").and_then(|v| v.as_str()) {
        return GitHubPollDecision::Authorized(token.to_string());
    }

    let error = data.get("error").and_then(|v| v.as_str()).unwrap_or("");
    match error {
        "authorization_pending" => GitHubPollDecision::Pending,
        "slow_down" => {
            let interval_ms = data
                .get("interval")
                .and_then(|v| v.as_u64())
                .map(|n| n * 1000)
                .unwrap_or_else(|| current_interval_ms.saturating_add(5000).max(1000));
            GitHubPollDecision::SlowDown { interval_ms }
        }
        other => {
            let desc = data
                .get("error_description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let suffix = if desc.is_empty() {
                String::new()
            } else {
                format!(": {desc}")
            };
            GitHubPollDecision::Failed(format!("Device flow failed: {other}{suffix}"))
        }
    }
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
    expires_in: u64,
}

/// Sign in with a device code and return the GitHub token.
async fn device_code_login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<String, String> {
    let cid = client_id();

    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", &cid)
        .append_pair("scope", "read:user")
        .finish();
    let device_resp = client
        .post(GITHUB_DEVICE_CODE_URL)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", COPILOT_USER_AGENT)
        .body(body)
        .send()
        .await
        .map_err(|e| format!("device code request failed: {e}"))?;

    if !device_resp.status().is_success() {
        let status = device_resp.status();
        let body = device_resp.text().await.unwrap_or_default();
        return Err(format!("device code error (HTTP {status}): {body}"));
    }

    let device: DeviceCodeResponse = device_resp
        .json()
        .await
        .map_err(|e| format!("bad device code response: {e}"))?;

    (progress.on_prompt)(&device.verification_uri, &device.user_code);

    poll_for_github_token(
        client,
        &cid,
        &device.device_code,
        device.interval,
        device.expires_in,
    )
    .await
}

async fn poll_for_github_token(
    client: &reqwest::Client,
    client_id: &str,
    device_code: &str,
    initial_interval: u64,
    expires_in: u64,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_in.max(1));
    let initial_multiplier = 1.2_f64;
    let slow_down_multiplier = 1.4_f64;
    let mut interval_ms: u64 = initial_interval.max(1) * 1000;
    let mut multiplier = initial_multiplier;
    let mut slow_down_count: u32 = 0;

    loop {
        if tokio::time::Instant::now() >= deadline {
            if slow_down_count > 0 {
                return Err("Device flow timed out after repeated slow_down responses. \
                     This is often caused by clock drift in WSL or VM environments."
                    .into());
            }
            return Err("Device flow timed out".into());
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let wait_ms = ((interval_ms as f64) * multiplier).ceil() as u64;
        let wait = Duration::from_millis(wait_ms).min(remaining);
        tokio::time::sleep(wait).await;

        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("device_code", device_code)
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:device_code")
            .finish();
        let resp = client
            .post(GITHUB_ACCESS_TOKEN_URL)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", COPILOT_USER_AGENT)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("token poll failed: {e}"))?;

        let data: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return Err(format!("bad token poll response: {e}")),
        };

        match github_poll_decision(&data, interval_ms) {
            GitHubPollDecision::Authorized(token) => return Ok(token),
            GitHubPollDecision::Pending => continue,
            GitHubPollDecision::SlowDown {
                interval_ms: next_interval_ms,
            } => {
                slow_down_count += 1;
                interval_ms = next_interval_ms;
                multiplier = slow_down_multiplier;
                continue;
            }
            GitHubPollDecision::Failed(message) => return Err(message),
        }
    }
}

/// Exchange a GitHub token, which Copilot keeps as the refresh token, for a
/// Copilot access token.
async fn fetch_tokens(
    client: &reqwest::Client,
    github_token: &str,
    token_url: &str,
    now: fn() -> u64,
) -> Result<CopilotTokens, String> {
    let mut req = client
        .get(token_url)
        .header("Accept", "application/json")
        .bearer_auth(github_token);
    for (k, v) in base_headers() {
        req = req.header(k, v);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("copilot token request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("copilot token error (HTTP {status}): {body}"));
    }

    let data: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("bad copilot token response: {e}"))?;

    let access_token = data
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or("missing 'token' in copilot response")?
        .to_string();
    let expires_at = data
        .get("expires_at")
        .and_then(|v| v.as_u64())
        .ok_or("missing 'expires_at' in copilot response")?;

    let api_base =
        base_url_from_token(&access_token).unwrap_or_else(|| DEFAULT_COPILOT_API_BASE.to_string());

    Ok(CopilotTokens {
        refresh_token: github_token.to_string(),
        access_token,
        expires_at,
        api_base,
        last_refresh: now(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopilotModel {
    pub id: String,
    pub name: String,
    pub vendor: Option<String>,
    pub family: Option<String>,
    pub capability_type: Option<String>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub policy_state: Option<String>,
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<String>,
}

impl From<CopilotModel> for protocol::ModelMetadata {
    fn from(model: CopilotModel) -> Self {
        let supports_reasoning = (!model.supported_reasoning_efforts.is_empty()).then_some(true);
        let parsed_reasoning_efforts: Vec<_> = model
            .supported_reasoning_efforts
            .iter()
            .filter_map(|effort| protocol::ReasoningEffort::parse(effort))
            .collect();
        Self {
            id: model.id,
            display_name: Some(model.name),
            context_window: model.context_window,
            max_output_tokens: model.max_output_tokens,
            supports_reasoning,
            supports_fast_mode: None,
            catalog: protocol::ModelCatalogMetadata {
                supported_reasoning_efforts: parsed_reasoning_efforts,
                ..Default::default()
            },
            input_modalities: None,
        }
    }
}

pub(crate) async fn fetch_available_models(
    client: &reqwest::Client,
    tokens: &CopilotTokens,
) -> Result<Vec<CopilotModel>, String> {
    let url = format!(
        "{}/models",
        crate::endpoint::trim_api_base(&tokens.api_base)
    );
    let mut req = client
        .get(&url)
        .header("Accept", "application/json")
        .bearer_auth(&tokens.access_token);
    for (k, v) in base_headers() {
        req = req.header(k, v);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("models request failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("models error (HTTP {status}): {body}"));
    }

    let data: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("bad models response: {e}"))?;

    parse_models_response(&data).ok_or_else(|| "missing 'data' array in models response".into())
}

fn infer_family(id: &str, name: &str, vendor: Option<&str>) -> Option<String> {
    let id_lower = id.to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();
    if id_lower.starts_with("claude-") || name_lower.contains("claude") {
        return Some("claude".to_string());
    }
    if id_lower.starts_with("gpt-") || name_lower.starts_with("gpt-") {
        return Some("gpt".to_string());
    }
    if id_lower.starts_with("gemini-") || name_lower.contains("gemini") {
        return Some("gemini".to_string());
    }
    if id_lower.starts_with("oswe-") || name_lower.contains("raptor") {
        return Some("oswe".to_string());
    }
    vendor.map(|v| v.to_ascii_lowercase())
}

/// The chat-capable models of a `/models` payload, sorted by id.
pub(crate) fn parse_models_response(data: &serde_json::Value) -> Option<Vec<CopilotModel>> {
    let entries = data.get("data").and_then(|v| v.as_array())?;
    let mut out: Vec<CopilotModel> = Vec::with_capacity(entries.len());
    for m in entries {
        let capability_type = m
            .pointer("/capabilities/type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !capability_type.is_empty() && capability_type != "chat" {
            continue;
        }
        let model_picker_enabled = m
            .get("model_picker_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !model_picker_enabled {
            continue;
        }
        let policy_state = m
            .pointer("/policy/state")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if policy_state.as_deref() == Some("disabled") {
            continue;
        }
        let id = match m.get("id").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        let name = m
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_string();
        let vendor = m
            .get("vendor")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let family = m
            .get("family")
            .and_then(|v| v.as_str())
            .or_else(|| m.get("model_family").and_then(|v| v.as_str()))
            .or_else(|| m.pointer("/capabilities/family").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
            .or_else(|| infer_family(&id, &name, vendor.as_deref()));
        let capability_type = if capability_type.is_empty() {
            None
        } else {
            Some(capability_type.to_string())
        };
        let supported_reasoning_efforts = m
            .get("supportedReasoningEfforts")
            .or_else(|| m.get("supported_reasoning_efforts"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let context_window = m
            .pointer("/capabilities/limits/max_context_window_tokens")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                m.pointer("/capabilities/limits/max_prompt_tokens")
                    .and_then(|v| v.as_u64())
            })
            .map(|v| v as u32);
        let max_output_tokens = m
            .pointer("/capabilities/limits/max_output_tokens")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        out.push(CopilotModel {
            id,
            name,
            vendor,
            family,
            capability_type,
            context_window,
            max_output_tokens,
            policy_state,
            supported_reasoning_efforts,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_test_support::http::spawn_json_response;

    #[test]
    fn client_id_decodes() {
        let cid = client_id();
        assert!(cid.starts_with("Iv1."));
        assert!(cid.len() > 10);
    }

    #[test]
    fn base_url_from_token_derives_api_host_from_proxy_endpoint() {
        let cases = [
            (
                "tid=abc;exp=9999;proxy-ep=proxy.individual.githubcopilot.com;sku=x",
                Some("https://api.individual.githubcopilot.com"),
            ),
            (
                "tid=abc;proxy-ep=proxy.business.githubcopilot.com",
                Some("https://api.business.githubcopilot.com"),
            ),
            (
                "proxy-ep=direct.example.com",
                Some("https://api.direct.example.com"),
            ),
            ("tid=abc;exp=9999;sku=x", None),
            ("", None),
        ];
        for (token, expected) in cases {
            assert_eq!(base_url_from_token(token).as_deref(), expected, "{token}");
        }
    }

    fn tokens(expires_at: u64) -> CopilotTokens {
        CopilotTokens {
            refresh_token: "r".into(),
            access_token: "a".into(),
            expires_at,
            api_base: DEFAULT_COPILOT_API_BASE.into(),
            last_refresh: 0,
        }
    }

    #[test]
    fn needs_refresh_within_a_minute_of_expiry() {
        assert!(Copilot::needs_refresh(&tokens(1_030), 1_000));
        assert!(Copilot::needs_refresh(&tokens(999), 1_000));
        assert!(!Copilot::needs_refresh(&tokens(4_600), 1_000));
    }

    #[test]
    fn base_headers_includes_expected_metadata() {
        let h = base_headers();
        let kv: std::collections::HashMap<&str, &str> = h.iter().copied().collect();
        assert_eq!(kv.get("User-Agent"), Some(&COPILOT_USER_AGENT));
        assert_eq!(kv.get("Editor-Version"), Some(&EDITOR_VERSION));
        assert_eq!(
            kv.get("Editor-Plugin-Version"),
            Some(&EDITOR_PLUGIN_VERSION)
        );
        assert_eq!(
            kv.get("Copilot-Integration-Id"),
            Some(&COPILOT_INTEGRATION_ID)
        );
    }

    fn copilot_model(id: &str, vendor: Option<&str>, family: Option<&str>) -> CopilotModel {
        CopilotModel {
            id: id.into(),
            name: id.into(),
            vendor: vendor.map(str::to_string),
            family: family.map(str::to_string),
            capability_type: None,
            context_window: None,
            max_output_tokens: None,
            policy_state: None,
            supported_reasoning_efforts: Vec::new(),
        }
    }

    #[test]
    fn select_wire_api_uses_model_metadata() {
        let vendor_model = copilot_model("enterprise-claude-alias", Some("Anthropic"), None);
        let family_model = copilot_model("corp-sonnet", None, Some("claude"));

        assert_eq!(
            select_wire_api("enterprise-claude-alias", Some(&vendor_model)),
            WireApi::AnthropicMessages
        );
        assert_eq!(
            select_wire_api("corp-sonnet", Some(&family_model)),
            WireApi::AnthropicMessages
        );
    }

    #[test]
    fn select_wire_api_routes_known_model_families() {
        assert_eq!(
            select_wire_api("claude-sonnet-4", None),
            WireApi::AnthropicMessages
        );
        assert_eq!(select_wire_api("gpt-5", None), WireApi::OpenAiResponses);
        assert_eq!(select_wire_api("oswe-1", None), WireApi::OpenAiResponses);
        assert_eq!(select_wire_api("gpt-4.1", None), WireApi::ChatCompletions);
    }

    #[test]
    fn github_poll_decision_classifies_success_pending_slowdown_and_errors() {
        assert_eq!(
            github_poll_decision(&serde_json::json!({"access_token": "github-token"}), 5_000),
            GitHubPollDecision::Authorized("github-token".to_string())
        );
        assert_eq!(
            github_poll_decision(
                &serde_json::json!({"error": "authorization_pending"}),
                5_000
            ),
            GitHubPollDecision::Pending
        );
        assert_eq!(
            github_poll_decision(&serde_json::json!({"error": "slow_down"}), 5_000),
            GitHubPollDecision::SlowDown {
                interval_ms: 10_000
            }
        );
        assert_eq!(
            github_poll_decision(
                &serde_json::json!({"error": "slow_down", "interval": 7}),
                5_000
            ),
            GitHubPollDecision::SlowDown { interval_ms: 7_000 }
        );
        assert_eq!(
            github_poll_decision(
                &serde_json::json!({"error": "bad_verification_code", "error_description": "nope"}),
                5_000
            ),
            GitHubPollDecision::Failed(
                "Device flow failed: bad_verification_code: nope".to_string()
            )
        );
    }

    #[tokio::test]
    async fn refresh_exchanges_the_github_token_and_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let (token_url, task) = spawn_json_response(
            serde_json::json!({
                "token": "tid=abc;proxy-ep=proxy.business.githubcopilot.com",
                "expires_at": 1_500_u64
            })
            .to_string(),
        )
        .await;
        let account = Account::in_dir(Copilot::new(token_url), tmp.path(), || 1_000);
        let mut stale = tokens(0);
        stale.refresh_token = "github-refresh".into();
        account.save(&stale).unwrap();

        let tokens = account.tokens(&crate::http_client()).await.unwrap();

        assert_eq!(tokens.refresh_token, "github-refresh");
        assert_eq!(tokens.expires_at, 1_500);
        assert_eq!(tokens.last_refresh, 1_000);
        assert_eq!(tokens.api_base, "https://api.business.githubcopilot.com");
        let request = task.await.unwrap();
        assert!(request.starts_with("GET / HTTP/1.1"));
        assert!(request
            .to_ascii_lowercase()
            .contains("authorization: bearer github-refresh"));
        let saved = account.load().unwrap();
        assert_eq!(saved.refresh_token, "github-refresh");
        assert_eq!(saved.api_base, "https://api.business.githubcopilot.com");
    }

    fn model(id: &str, capability_type: Option<&str>, picker: Option<bool>) -> serde_json::Value {
        let mut v = serde_json::json!({"id": id, "name": format!("{id} Name")});
        if let Some(c) = capability_type {
            v["capabilities"] = serde_json::json!({"type": c});
        }
        if let Some(p) = picker {
            v["model_picker_enabled"] = serde_json::json!(p);
        }
        v
    }

    #[test]
    fn parse_models_returns_none_when_data_array_missing() {
        let v = serde_json::json!({});
        assert!(parse_models_response(&v).is_none());
    }

    #[test]
    fn parse_models_filters_out_non_chat_capabilities() {
        let v = serde_json::json!({"data": [
            model("a", Some("chat"), None),
            model("b", Some("embeddings"), None),
            model("c", Some(""), None),
        ]});
        let ms = parse_models_response(&v).unwrap();
        let ids: Vec<_> = ms.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"a"));
        assert!(ids.contains(&"c"));
        assert!(!ids.contains(&"b"));
    }

    #[test]
    fn parse_models_filters_out_disabled_picker_entries() {
        let v = serde_json::json!({"data": [
            model("on", None, Some(true)),
            model("off", None, Some(false)),
        ]});
        let ms = parse_models_response(&v).unwrap();
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].id, "on");
    }

    #[test]
    fn parse_models_filters_out_policy_disabled_entries() {
        let v = serde_json::json!({"data": [
            {"id": "enabled", "capabilities": {"type": "chat"}, "policy": {"state": "enabled"}},
            {"id": "disabled", "capabilities": {"type": "chat"}, "policy": {"state": "disabled"}},
            {"id": "unconfigured", "capabilities": {"type": "chat"}, "policy": {"state": "unconfigured"}}
        ]});
        let ms = parse_models_response(&v).unwrap();
        let ids: Vec<_> = ms.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["enabled", "unconfigured"]);
        assert_eq!(ms[0].policy_state.as_deref(), Some("enabled"));
    }

    #[test]
    fn parse_models_skips_entries_without_id_and_defaults_picker_enabled() {
        let v = serde_json::json!({"data": [
            {"name": "no-id"},
            model("ok", None, None),
        ]});
        let ms = parse_models_response(&v).unwrap();
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].id, "ok");
    }

    #[test]
    fn parse_models_extracts_token_limits() {
        let entry = |limits: serde_json::Value| {
            serde_json::json!({"data": [{
                "id": "m", "model_picker_enabled": true,
                "capabilities": {"type": "chat", "limits": limits}
            }]})
        };
        let ms = parse_models_response(&entry(serde_json::json!({
            "max_context_window_tokens": 128000,
            "max_prompt_tokens": 8000,
            "max_output_tokens": 4096,
        })))
        .unwrap();
        assert_eq!(ms[0].context_window, Some(128000));
        assert_eq!(ms[0].max_output_tokens, Some(4096));

        let ms =
            parse_models_response(&entry(serde_json::json!({"max_prompt_tokens": 8000}))).unwrap();
        assert_eq!(ms[0].context_window, Some(8000));
    }

    #[test]
    fn parse_models_sorts_by_id_and_dedups() {
        let v = serde_json::json!({"data": [
            model("zzz", None, None),
            model("aaa", None, None),
            model("aaa", None, None),
            model("mmm", None, None),
        ]});
        let ms = parse_models_response(&v).unwrap();
        let ids: Vec<_> = ms.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["aaa", "mmm", "zzz"]);
    }

    #[test]
    fn parse_models_extracts_identity_metadata() {
        let v = serde_json::json!({"data": [
            {"id": "naked-id", "model_picker_enabled": true, "capabilities": {"type": "chat"}},
            {"id": "m", "name": "M", "vendor": "openai", "family": "claude",
             "model_picker_enabled": true, "capabilities": {"type": "chat"}},
            {"id": "claude-sonnet-4.6", "name": "Claude Sonnet 4.6",
             "model_picker_enabled": true, "capabilities": {"type": "chat"}},
        ]});
        let ms = parse_models_response(&v).unwrap();
        let by_id = |id: &str| ms.iter().find(|m| m.id == id).unwrap();
        assert_eq!(by_id("naked-id").name, "naked-id");
        assert!(by_id("naked-id").vendor.is_none());
        assert_eq!(by_id("m").vendor.as_deref(), Some("openai"));
        assert_eq!(by_id("m").family.as_deref(), Some("claude"));
        assert_eq!(by_id("m").capability_type.as_deref(), Some("chat"));
        assert_eq!(by_id("claude-sonnet-4.6").family.as_deref(), Some("claude"));
    }

    #[test]
    fn parse_models_captures_supported_reasoning_efforts() {
        let v = serde_json::json!({"data": [{
            "id": "m", "model_picker_enabled": true,
            "supportedReasoningEfforts": ["low", "high"],
            "capabilities": {"type": "chat"}
        }]});
        let ms = parse_models_response(&v).unwrap();
        assert_eq!(ms[0].supported_reasoning_efforts, vec!["low", "high"]);
    }
}
