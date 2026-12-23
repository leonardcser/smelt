//! Kimi Code: device-code sign-in, authenticated API requests, the account's
//! models and its usage.

use crate::auth::{
    Account, AccountError, AuthProvider, AuthenticatedResponse, LoginProgress, OAuthProvider,
};
use crate::usage::{parse_iso_time_ms, ManagedUsageReport, ManagedUsageRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;

pub const API_BASE: &str = "https://api.kimi.com/coding/v1";
pub(crate) const OAUTH_HOST: &str = "https://auth.kimi.com";
const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct KimiCodeModelInfo {
    pub id: String,
    pub context_length: Option<u32>,
    pub supports_reasoning: Option<bool>,
    pub supports_image_in: Option<bool>,
    pub supports_video_in: Option<bool>,
    pub supports_tool_use: Option<bool>,
    pub display_name: Option<String>,
}

impl KimiCodeModelInfo {
    pub fn from_json(item: &serde_json::Value) -> Option<Self> {
        let id = item["id"].as_str()?.to_string();
        let display_name = item["display_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(Self {
            id,
            context_length: json_u32(&item["context_length"]),
            supports_reasoning: item.get("supports_reasoning").and_then(|v| v.as_bool()),
            supports_image_in: item.get("supports_image_in").and_then(|v| v.as_bool()),
            supports_video_in: item.get("supports_video_in").and_then(|v| v.as_bool()),
            supports_tool_use: item.get("supports_tool_use").and_then(|v| v.as_bool()),
            display_name,
        })
    }

    pub fn matches_name(&self, model: &str) -> bool {
        self.id.eq_ignore_ascii_case(model)
            || self
                .display_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(model))
    }
}

impl From<KimiCodeModelInfo> for protocol::ModelMetadata {
    fn from(model: KimiCodeModelInfo) -> Self {
        let mut input_modalities = vec!["text".to_string()];
        if model.supports_image_in == Some(true) {
            input_modalities.push("image".to_string());
        }
        if model.supports_video_in == Some(true) {
            input_modalities.push("video".to_string());
        }
        Self {
            id: model.id,
            display_name: model.display_name,
            context_window: model.context_length,
            max_output_tokens: None,
            supports_reasoning: model.supports_reasoning,
            supports_fast_mode: None,
            catalog: protocol::ModelCatalogMetadata::default(),
            input_modalities: Some(input_modalities),
        }
    }
}

pub(crate) fn json_u32(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse::<u64>().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KimiCodeTokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Local login identity, preserved when the provider rotates refresh tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_scope: Option<String>,
    pub expires_at: u64,
    #[serde(default)]
    pub scope: String,
    #[serde(default = "default_bearer")]
    pub token_type: String,
}

pub(crate) fn default_bearer() -> String {
    "Bearer".to_string()
}

pub(crate) fn parse_managed_usage_payload(payload: &Value, now: u64) -> ManagedUsageReport {
    let Some(rec) = payload.as_object() else {
        return ManagedUsageReport {
            summary: None,
            limits: Vec::new(),
            ..Default::default()
        };
    };

    let summary = to_usage_row(rec.get("usage"), "Weekly limit", now);
    let mut limits = Vec::new();
    if let Some(items) = rec.get("limits").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            let detail = item_obj
                .get("detail")
                .and_then(Value::as_object)
                .unwrap_or(item_obj);
            let empty = serde_json::Map::new();
            let window = item_obj
                .get("window")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let label = limit_label(item_obj, detail, window, idx);
            if let Some(row) = to_usage_row(Some(&Value::Object(detail.clone())), &label, now) {
                limits.push(row);
            }
        }
    }

    ManagedUsageReport {
        summary,
        limits,
        ..Default::default()
    }
}

fn to_usage_row(raw: Option<&Value>, default_label: &str, now: u64) -> Option<ManagedUsageRow> {
    let raw = raw?.as_object()?;
    let limit = to_int(raw.get("limit"));
    let mut used = to_int(raw.get("used"));
    if used.is_none() {
        if let (Some(remaining), Some(limit)) = (to_int(raw.get("remaining")), limit) {
            used = limit.checked_sub(remaining);
        }
    }
    let label = string_field(raw, "name")
        .or_else(|| string_field(raw, "title"))
        .unwrap_or_else(|| default_label.to_string());
    Some(ManagedUsageRow {
        label,
        used: used.filter(|value| *value >= 0)?,
        limit: limit.unwrap_or(0),
        reset_at_ms: reset_at_ms_from(raw, now),
    })
}

fn limit_label(
    item: &serde_json::Map<String, Value>,
    detail: &serde_json::Map<String, Value>,
    window: &serde_json::Map<String, Value>,
    idx: usize,
) -> String {
    for key in ["name", "title", "scope"] {
        if let Some(value) = string_field(item, key).or_else(|| string_field(detail, key)) {
            return value;
        }
    }
    let duration = to_int(
        window
            .get("duration")
            .or_else(|| item.get("duration"))
            .or_else(|| detail.get("duration")),
    );
    let time_unit = window
        .get("timeUnit")
        .or_else(|| item.get("timeUnit"))
        .or_else(|| detail.get("timeUnit"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(duration) = duration {
        if time_unit.contains("MINUTE") {
            if duration >= 60 && duration % 60 == 0 {
                return format!("{}h limit", duration / 60);
            }
            return format!("{duration}m limit");
        }
        if time_unit.contains("HOUR") {
            return format!("{duration}h limit");
        }
        if time_unit.contains("DAY") {
            return format!("{duration}d limit");
        }
        return format!("{duration}s limit");
    }
    format!("Limit #{}", idx + 1)
}

/// When the window resets, in Unix milliseconds. `now` is Unix seconds.
fn reset_at_ms_from(raw: &serde_json::Map<String, Value>, now: u64) -> Option<i64> {
    for key in ["reset_at", "resetAt", "reset_time", "resetTime"] {
        if let Some(stamp) = raw
            .get(key)
            .and_then(Value::as_str)
            .and_then(parse_iso_time_ms)
        {
            return Some(stamp);
        }
    }
    ["reset_in", "resetIn", "ttl", "window"]
        .iter()
        .find_map(|key| to_int(raw.get(*key)).filter(|seconds| *seconds > 0))
        .map(|seconds| (now as i64).saturating_add(seconds).saturating_mul(1000))
}

fn to_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|n| n.trunc() as i64)),
        Value::String(s) => s
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| n.trunc() as i64),
        _ => None,
    }
}

fn string_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn api_error_message(body: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(body).ok()?;
    payload
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/error/message").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Kimi Code accounts, with the servers and headers of their requests.
pub(crate) struct KimiCode {
    oauth_host: String,
    api_base: String,
    headers: LazyLock<KimiHeaders>,
}

impl KimiCode {
    pub(crate) fn account() -> Account<Self> {
        let oauth_host = std::env::var("KIMI_CODE_OAUTH_HOST")
            .or_else(|_| std::env::var("KIMI_OAUTH_HOST"))
            .unwrap_or_else(|_| OAUTH_HOST.to_string());
        let api_base = std::env::var("KIMI_CODE_BASE_URL").unwrap_or_else(|_| API_BASE.to_string());
        Account::new(Self {
            oauth_host: crate::normalize_api_base(&oauth_host),
            api_base: crate::normalize_api_base(&api_base),
            headers: LazyLock::new(request_headers),
        })
    }
}

impl OAuthProvider for KimiCode {
    const KIND: AuthProvider = AuthProvider::KimiCode;
    const TOKENS_ENV: &'static str = "SMELT_KIMI_CODE_TOKENS";
    const SIGNED_OUT: &'static str = "not logged in to Kimi Code";

    type Tokens = KimiCodeTokens;
    type Model = KimiCodeModelInfo;

    fn expires_at(tokens: &KimiCodeTokens) -> u64 {
        tokens.expires_at
    }

    fn identity(tokens: &KimiCodeTokens) -> (&'static str, &str) {
        ("refresh_token", &tokens.refresh_token)
    }

    fn usage_scope(tokens: &KimiCodeTokens) -> String {
        tokens
            .account_scope
            .clone()
            .unwrap_or_else(|| Account::<Self>::fingerprint_of(tokens))
    }

    async fn refresh(
        &self,
        client: &reqwest::Client,
        stale: &KimiCodeTokens,
        _stored: &KimiCodeTokens,
        now: fn() -> u64,
    ) -> Result<KimiCodeTokens, AccountError> {
        let mut fresh = refresh_access_token(client, self, &stale.refresh_token, now).await?;
        fresh.account_scope = Some(Self::usage_scope(stale));
        Ok(fresh)
    }

    fn save_error(error: String) -> AccountError {
        AccountError::Terminal(error)
    }

    async fn fetch_models(
        &self,
        client: &reqwest::Client,
        tokens: &KimiCodeTokens,
    ) -> Result<Vec<KimiCodeModelInfo>, AccountError> {
        fetch_models(client, self, &tokens.access_token).await
    }
}

/// The models of the signed-in account, fetched and cached.
pub(crate) async fn discover_models(
    client: &reqwest::Client,
) -> Result<Vec<KimiCodeModelInfo>, AccountError> {
    let account = KimiCode::account();
    let tokens = account.tokens(client).await?;
    let models = account.provider.fetch_models(client, &tokens).await?;
    account.cache_models(&tokens, &models);
    Ok(models)
}

pub(crate) fn cached_model(model: &str) -> Option<KimiCodeModelInfo> {
    KimiCode::account()
        .cached_models()
        .into_iter()
        .find(|info| info.matches_name(model))
}

/// The headers that identify this client and device to Kimi.
pub struct KimiHeaders([(&'static str, String); 7]);

impl KimiHeaders {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.0.iter().map(|(name, value)| (*name, value.as_str()))
    }

    fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        self.iter().fold(request, |request, (name, value)| {
            request.header(name, value)
        })
    }
}

pub(crate) fn request_headers() -> KimiHeaders {
    let version = env!("CARGO_PKG_VERSION");
    let os = std::env::consts::OS;
    KimiHeaders([
        ("User-Agent", format!("smelt/{version}")),
        ("X-Msh-Platform", "kimi_code_cli".into()),
        ("X-Msh-Version", version.into()),
        (
            "X-Msh-Device-Name",
            ascii_header(&std::env::var("HOSTNAME").unwrap_or_default()),
        ),
        (
            "X-Msh-Device-Model",
            ascii_header(&format!("{os} {}", std::env::consts::ARCH)),
        ),
        ("X-Msh-Os-Version", ascii_header(os)),
        ("X-Msh-Device-Id", device_id()),
    ])
}

fn device_id() -> String {
    let path = smelt_paths::auth_path("kimi-code-device-id");
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim();
        if !id.is_empty() {
            return id.to_string();
        }
    }
    let id = crate::random_uuid();
    let _ = smelt_paths::write_private(&path, id.as_bytes());
    id
}

fn ascii_header(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
        .collect();
    match cleaned.trim() {
        "" => "unknown".into(),
        cleaned => cleaned.into(),
    }
}

pub(crate) struct OAuthResponse {
    pub status: u16,
    pub body: String,
    pub json: serde_json::Value,
}

pub(crate) struct OAuthFormRequest {
    pub url: String,
    pub body: String,
}

pub(crate) fn build_oauth_form_request(
    kimi: &KimiCode,
    path: &str,
    params: &[(&str, &str)],
) -> OAuthFormRequest {
    OAuthFormRequest {
        url: format!("{}{}", kimi.oauth_host, path),
        body: url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().copied())
            .finish(),
    }
}

pub(crate) async fn post_form(
    client: &reqwest::Client,
    kimi: &KimiCode,
    path: &str,
    params: &[(&str, &str)],
) -> Result<OAuthResponse, String> {
    let spec = build_oauth_form_request(kimi, path, params);
    let resp = kimi
        .headers
        .apply(client.post(&spec.url))
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(spec.body)
        .send()
        .await
        .map_err(|e| format!("OAuth request failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let json = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    Ok(OAuthResponse { status, body, json })
}

pub(crate) fn oauth_error(resp: &OAuthResponse, context: &str) -> String {
    let detail = resp.json["error_description"]
        .as_str()
        .or_else(|| resp.json["detail"].as_str())
        .or_else(|| resp.json["message"].as_str())
        .or_else(|| resp.json["error"].as_str())
        .unwrap_or(resp.body.as_str());
    format!("{context} (HTTP {}): {detail}", resp.status)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DevicePollDecision {
    Authorized,
    Continue { interval: u64 },
    Expired,
    Denied,
}

pub(crate) fn device_poll_decision(
    resp: &OAuthResponse,
    interval: u64,
) -> Result<DevicePollDecision, String> {
    if resp.status == 200 {
        return Ok(DevicePollDecision::Authorized);
    }

    match resp.json["error"].as_str().unwrap_or_default() {
        "authorization_pending" => Ok(DevicePollDecision::Continue { interval }),
        "slow_down" => Ok(DevicePollDecision::Continue {
            interval: interval.saturating_add(5),
        }),
        "expired_token" => Ok(DevicePollDecision::Expired),
        "access_denied" => Ok(DevicePollDecision::Denied),
        _ => Err(oauth_error(resp, "Device token polling failed")),
    }
}

pub(crate) async fn login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<(), String> {
    let account = KimiCode::account();
    let tokens = device_code_login(client, progress, &account.provider, account.now).await?;
    let models = account
        .provider
        .fetch_models(client, &tokens)
        .await
        .unwrap_or_default();
    account.save(&tokens).map_err(|error| error.to_string())?;
    if !models.is_empty() {
        account.cache_models(&tokens, &models);
    }
    Ok(())
}

async fn device_code_login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
    kimi: &KimiCode,
    now: fn() -> u64,
) -> Result<KimiCodeTokens, String> {
    let auth = post_form(
        client,
        kimi,
        "/api/oauth/device_authorization",
        &[("client_id", CLIENT_ID)],
    )
    .await?;
    if auth.status != 200 {
        return Err(oauth_error(&auth, "Device authorization failed"));
    }

    let user_code = auth.json["user_code"].as_str().unwrap_or_default();
    let device_code = auth.json["device_code"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("device authorization response missing device_code")?;
    let callback_url = auth.json["verification_uri_complete"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("device authorization response missing verification_uri_complete")?;
    let mut interval = auth.json["interval"].as_u64().unwrap_or(5);
    let expires_at = now().saturating_add(auth.json["expires_in"].as_u64().unwrap_or(15 * 60));
    (progress.on_prompt)(callback_url, user_code);

    while now() < expires_at {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let resp = post_form(
            client,
            kimi,
            "/api/oauth/token",
            &[
                ("client_id", CLIENT_ID),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )
        .await?;

        match device_poll_decision(&resp, interval)? {
            DevicePollDecision::Authorized => {
                return token_from_response_at(&resp.json, now());
            }
            DevicePollDecision::Continue {
                interval: next_interval,
            } => interval = next_interval,
            DevicePollDecision::Expired => {
                return Err("Kimi Code authorization expired; run login again".to_string());
            }
            DevicePollDecision::Denied => {
                return Err("Kimi Code authorization was denied".to_string())
            }
        }
    }

    Err("Kimi Code authorization expired; run login again".to_string())
}

pub(crate) fn token_from_response_at(
    value: &serde_json::Value,
    now: u64,
) -> Result<KimiCodeTokens, String> {
    let access_token = value["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("OAuth response missing access_token")?
        .to_string();
    let refresh_token = value["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("OAuth response missing refresh_token")?
        .to_string();
    let expires_in = value["expires_in"]
        .as_u64()
        .ok_or("OAuth response missing expires_in")?;
    Ok(KimiCodeTokens {
        access_token,
        refresh_token,
        account_scope: None,
        expires_at: now.saturating_add(expires_in),
        scope: value["scope"].as_str().unwrap_or_default().to_string(),
        token_type: value["token_type"].as_str().unwrap_or("Bearer").to_string(),
    })
}

pub(crate) async fn refresh_access_token(
    client: &reqwest::Client,
    kimi: &KimiCode,
    refresh_token: &str,
    now: fn() -> u64,
) -> Result<KimiCodeTokens, AccountError> {
    let resp = post_form(
        client,
        kimi,
        "/api/oauth/token",
        &[
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
    )
    .await
    .map_err(AccountError::Retryable)?;
    if resp.status != 200 {
        return Err(refresh_error(&resp));
    }
    token_from_response_at(&resp.json, now()).map_err(AccountError::Terminal)
}

fn refresh_error(resp: &OAuthResponse) -> AccountError {
    let message = oauth_error(resp, "Token refresh failed");
    let error_code = resp.json["error"].as_str().unwrap_or_default();
    let detail = message.to_ascii_lowercase();
    let invalid_refresh_token = detail.contains("refresh token")
        && ["invalid", "expired", "revoked", "reused"]
            .iter()
            .any(|word| detail.contains(word));

    if resp.status == 401
        || matches!(
            error_code,
            "invalid_grant" | "invalid_token" | "expired_token" | "invalid_refresh_token"
        )
        || invalid_refresh_token
    {
        AccountError::Unauthenticated(message)
    } else if retryable_status(resp.status) {
        AccountError::Retryable(message)
    } else {
        AccountError::Terminal(message)
    }
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || status >= 500
}

pub(crate) async fn authenticated_request(
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    client: &reqwest::Client,
) -> Result<AuthenticatedResponse, String> {
    let account = KimiCode::account();
    let tokens = account.fresh_tokens(client).await?;
    let kimi = &account.provider;
    let path = authenticated_path(path)?;
    let url = format!("{}{path}", kimi.api_base);
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| format!("invalid HTTP method: {e}"))?;
    let mut req = kimi
        .headers
        .apply(client.request(method, url))
        .bearer_auth(&tokens.access_token)
        .header("Accept", "application/json");
    if let Some(body) = body {
        req = req.header("Content-Type", "application/json").body(body);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("authenticated request failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok(AuthenticatedResponse { status, body })
}

pub(crate) fn authenticated_path(path: &str) -> Result<&str, String> {
    if !path.starts_with('/') || path.contains("..") || path.contains("//") {
        return Err("invalid authenticated request path".to_string());
    }
    Ok(path)
}

pub(crate) async fn managed_usage(client: &reqwest::Client) -> Result<ManagedUsageReport, String> {
    let resp = authenticated_request("GET", "/usages", None, client).await?;
    if resp.status != 200 {
        let message = api_error_message(&resp.body).unwrap_or_else(|| match resp.status {
            401 => "Authorization failed. Please run `smelt auth`.".to_string(),
            403 => "Usage unavailable for this account.".to_string(),
            404 => "Usage endpoint not available. Try Kimi For Coding.".to_string(),
            _ => "Usage unavailable right now. Try again later.".to_string(),
        });
        return Err(message);
    }
    let payload: Value = serde_json::from_str(&resp.body)
        .map_err(|_| "Usage response was invalid. Try again later.".to_string())?;
    Ok(parse_managed_usage_payload(&payload, crate::unix_now()))
}

pub(crate) fn parse_models_response(json: &serde_json::Value) -> Vec<KimiCodeModelInfo> {
    json["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(KimiCodeModelInfo::from_json)
        .collect()
}

async fn fetch_models(
    client: &reqwest::Client,
    kimi: &KimiCode,
    token: &str,
) -> Result<Vec<KimiCodeModelInfo>, AccountError> {
    let resp = kimi
        .headers
        .apply(client.get(format!("{}/models", kimi.api_base)))
        .bearer_auth(token)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| AccountError::Retryable(format!("Kimi Code models request failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        let message = format!("Kimi Code models request failed (HTTP {status}): {body}");
        return Err(if status == 401 {
            AccountError::Unauthenticated(message)
        } else if retryable_status(status) {
            AccountError::Retryable(message)
        } else {
            AccountError::Terminal(message)
        });
    }
    let json = resp.json::<serde_json::Value>().await.map_err(|e| {
        AccountError::Terminal(format!("Kimi Code models response was invalid JSON: {e}"))
    })?;
    Ok(parse_models_response(&json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_test_support::http::{spawn_http_response, spawn_json_response};

    #[test]
    fn parse_models_response_keeps_kimi_metadata() {
        let json = serde_json::json!({"data": [{
            "id": "moonshot-v1",
            "context_length": 131072,
            "supports_reasoning": false,
            "supports_image_in": true,
            "supports_video_in": false,
            "supports_tool_use": true,
            "display_name": "Moonshot V1"
        }]});

        let models = parse_models_response(&json);

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "moonshot-v1");
        assert_eq!(models[0].context_length, Some(131_072));
        assert_eq!(models[0].supports_reasoning, Some(false));
        assert_eq!(models[0].supports_image_in, Some(true));
        assert_eq!(models[0].supports_video_in, Some(false));
        assert_eq!(models[0].supports_tool_use, Some(true));
        assert!(models[0].matches_name("Moonshot V1"));
    }

    #[test]
    fn parse_managed_usage_payload_matches_kimi_usage_shape() {
        let parsed = parse_managed_usage_payload(
            &serde_json::json!({
                "usage": { "used": 40.9, "limit": "1000", "name": "Weekly limit" },
                "limits": [
                    { "detail": { "used": 1.9, "limit": 100 }, "window": { "duration": 300.0, "timeUnit": "MINUTE" } },
                    { "detail": { "remaining": 10, "limit": 50 }, "window": { "duration": 24, "timeUnit": "HOUR" } },
                    { "name": "Daily cap", "detail": { "used": 5, "limit": 100 }, "window": { "duration": 1440, "timeUnit": "MINUTE" } }
                ]
            }),
            1_000,
        );

        assert_eq!(
            parsed.summary,
            Some(ManagedUsageRow {
                label: "Weekly limit".into(),
                used: 40,
                limit: 1000,
                reset_at_ms: None,
            })
        );
        assert_eq!(parsed.limits[0].label, "5h limit");
        assert_eq!(parsed.limits[0].used, 1);
        assert_eq!(parsed.limits[1].label, "24h limit");
        assert_eq!(parsed.limits[1].used, 40);
        assert_eq!(parsed.limits[2].label, "Daily cap");
    }

    #[test]
    fn unknown_usage_is_not_reported_as_zero() {
        for used in [
            serde_json::Value::Null,
            serde_json::json!("unknown"),
            serde_json::json!("NaN"),
        ] {
            let report = parse_managed_usage_payload(
                &serde_json::json!({"limits": [{"used": used, "limit": 100}]}),
                0,
            );
            assert!(report.limits.is_empty());
        }
        let report = parse_managed_usage_payload(
            &serde_json::json!({"limits": [{"limit": i64::MAX, "remaining": i64::MIN}]}),
            0,
        );
        assert!(report.limits.is_empty());
    }

    #[test]
    fn usage_reset_times_remain_absolute_in_cached_reports() {
        let report = parse_managed_usage_payload(
            &serde_json::json!({
                "limits": [
                    { "used": 1, "limit": 100, "reset_at": "2030-01-01T00:00:00Z" },
                    { "used": 2, "limit": 100, "reset_in": 300 },
                    { "used": 3, "limit": 100, "reset_at": "invalid", "ttl": 60 }
                ]
            }),
            1000,
        );
        assert_eq!(report.limits[0].reset_at_ms, Some(1_893_456_000_000));
        assert_eq!(report.limits[1].reset_at_ms, Some(1_300_000));
        assert_eq!(report.limits[2].reset_at_ms, Some(1_060_000));
    }

    #[test]
    fn json_u32_accepts_positive_numbers_and_numeric_strings_only() {
        assert_eq!(json_u32(&serde_json::json!(42)), Some(42));
        assert_eq!(json_u32(&serde_json::json!("42")), Some(42));
        assert_eq!(json_u32(&serde_json::json!(0)), None);
        assert_eq!(json_u32(&serde_json::json!("0")), None);
        assert_eq!(json_u32(&serde_json::json!("nope")), None);
        assert_eq!(json_u32(&serde_json::json!(u64::MAX)), None);
    }

    #[test]
    fn token_from_response_requires_core_fields() {
        let missing_access = token_from_response_at(
            &serde_json::json!({
                "refresh_token": "refresh",
                "expires_in": 60
            }),
            100,
        )
        .unwrap_err();
        assert!(missing_access.contains("access_token"));

        let missing_refresh = token_from_response_at(
            &serde_json::json!({
                "access_token": "access",
                "expires_in": 60
            }),
            100,
        )
        .unwrap_err();
        assert!(missing_refresh.contains("refresh_token"));

        let missing_expiry = token_from_response_at(
            &serde_json::json!({
                "access_token": "access",
                "refresh_token": "refresh"
            }),
            100,
        )
        .unwrap_err();
        assert!(missing_expiry.contains("expires_in"));
    }

    #[test]
    fn token_from_response_uses_supplied_now_and_defaults_optional_fields() {
        let tokens = token_from_response_at(
            &serde_json::json!({
                "access_token": "access",
                "refresh_token": "refresh",
                "expires_in": 60
            }),
            1_000,
        )
        .unwrap();

        assert_eq!(tokens.access_token, "access");
        assert_eq!(tokens.refresh_token, "refresh");
        assert_eq!(tokens.scope, "");
        assert_eq!(tokens.token_type, "Bearer");
        assert_eq!(tokens.expires_at, 1_060);
    }

    #[test]
    fn device_poll_decision_classifies_pending_slowdown_and_terminal_errors() {
        let pending = OAuthResponse {
            status: 400,
            body: String::new(),
            json: serde_json::json!({"error": "authorization_pending"}),
        };
        assert_eq!(
            device_poll_decision(&pending, 5).unwrap(),
            DevicePollDecision::Continue { interval: 5 }
        );

        let slow_down = OAuthResponse {
            status: 400,
            body: String::new(),
            json: serde_json::json!({"error": "slow_down"}),
        };
        assert_eq!(
            device_poll_decision(&slow_down, 5).unwrap(),
            DevicePollDecision::Continue { interval: 10 }
        );

        let expired = OAuthResponse {
            status: 400,
            body: String::new(),
            json: serde_json::json!({"error": "expired_token"}),
        };
        assert_eq!(
            device_poll_decision(&expired, 5).unwrap(),
            DevicePollDecision::Expired
        );
    }

    #[test]
    fn refresh_errors_distinguish_invalid_credentials_from_transient_failures() {
        let invalid_grant = OAuthResponse {
            status: 400,
            body: String::new(),
            json: serde_json::json!({
                "error": "invalid_grant",
                "error_description": "refresh token was revoked"
            }),
        };
        let rate_limited = OAuthResponse {
            status: 429,
            body: "try later".into(),
            json: serde_json::Value::Null,
        };
        let bad_request = OAuthResponse {
            status: 400,
            body: "unsupported client configuration".into(),
            json: serde_json::Value::Null,
        };

        assert!(matches!(
            refresh_error(&invalid_grant),
            AccountError::Unauthenticated(_)
        ));
        assert!(matches!(
            refresh_error(&rate_limited),
            AccountError::Retryable(_)
        ));
        assert!(matches!(
            refresh_error(&bad_request),
            AccountError::Terminal(_)
        ));
    }

    #[test]
    fn oauth_error_prefers_structured_fields_before_raw_body() {
        let resp = OAuthResponse {
            status: 400,
            body: "raw body".into(),
            json: serde_json::json!({"message": "structured message"}),
        };
        assert_eq!(
            oauth_error(&resp, "Refresh failed"),
            "Refresh failed (HTTP 400): structured message"
        );

        let raw = OAuthResponse {
            status: 500,
            body: "server exploded".into(),
            json: serde_json::Value::Null,
        };
        assert_eq!(
            oauth_error(&raw, "Refresh failed"),
            "Refresh failed (HTTP 500): server exploded"
        );
    }

    fn kimi(oauth_host: String) -> KimiCode {
        KimiCode {
            oauth_host,
            api_base: "http://127.0.0.1:9".to_string(),
            headers: LazyLock::new(|| KimiHeaders([const { ("X-Test", String::new()) }; 7])),
        }
    }

    fn tokens(name: &str, expires_at: u64) -> KimiCodeTokens {
        KimiCodeTokens {
            access_token: format!("{name}-access"),
            refresh_token: format!("{name}-refresh"),
            expires_at,
            scope: String::new(),
            token_type: default_bearer(),
            account_scope: None,
        }
    }

    #[tokio::test]
    async fn fresh_tokens_are_used_without_a_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let account = Account::in_dir(kimi("http://127.0.0.1:9".into()), tmp.path(), || 1_000);
        account.save(&tokens("cached", 4_600)).unwrap();

        let current = account.tokens(&crate::http_client()).await.unwrap();

        assert_eq!(current.access_token, "cached-access");
    }

    #[tokio::test]
    async fn expired_tokens_are_refreshed_and_keep_their_usage_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let (host, task) = spawn_json_response(
            r#"{"access_token":"fresh-access","refresh_token":"fresh-refresh","expires_in":120}"#,
        )
        .await;
        let account = Account::in_dir(kimi(host), tmp.path(), || 1_000);
        let expired = tokens("expired", 999);
        account.save(&expired).unwrap();

        let current = account.tokens(&crate::http_client()).await.unwrap();

        assert_eq!(current.access_token, "fresh-access");
        let request = task.await.unwrap();
        assert!(request.starts_with("POST /api/oauth/token HTTP/1.1"));
        assert!(request.contains("grant_type=refresh_token"), "{request}");
        assert!(
            request.contains("refresh_token=expired-refresh"),
            "{request}"
        );
        let fresh = account.load().unwrap();
        assert_eq!(fresh.access_token, "fresh-access");
        assert_eq!(fresh.refresh_token, "fresh-refresh");
        let scope = KimiCode::usage_scope;
        assert_eq!(scope(&fresh), scope(&expired));
        let mut rotated_again = fresh.clone();
        rotated_again.refresh_token = "next-refresh".into();
        assert_eq!(scope(&rotated_again), scope(&expired));
        rotated_again.account_scope = None;
        assert_ne!(scope(&rotated_again), scope(&expired));
    }

    #[tokio::test]
    async fn revoked_refresh_token_asks_to_sign_in_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (host, task) = spawn_http_response(
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"refresh token was revoked"}"#,
        )
        .await;
        let account = Account::in_dir(kimi(host), tmp.path(), || 1_000);
        account.save(&tokens("revoked", 999)).unwrap();
        let login = account.model_snapshot().0.unwrap();

        let outcome = account.refresh_models(&crate::http_client(), login).await;

        assert!(matches!(
            outcome,
            crate::auth::ManagedModelsRefreshOutcome::Unauthenticated(message)
                if message.contains("run `smelt auth`")
        ));
        let request = task.await.unwrap();
        assert!(
            request.contains("refresh_token=revoked-refresh"),
            "{request}"
        );
    }

    #[test]
    fn build_oauth_form_request_uses_env_host_and_urlencoded_body() {
        let kimi = kimi("https://auth.example".to_string());

        let req = build_oauth_form_request(
            &kimi,
            "/api/oauth/token",
            &[
                ("client_id", "client-1"),
                ("scope", "a b"),
                ("redirect", "x/y"),
            ],
        );

        assert_eq!(req.url, "https://auth.example/api/oauth/token");
        assert_eq!(req.body, "client_id=client-1&scope=a+b&redirect=x%2Fy");
    }
}
