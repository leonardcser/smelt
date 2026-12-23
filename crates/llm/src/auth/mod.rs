//! OAuth accounts for managed providers: login and logout, stored
//! credentials, cached model lists, and subscription usage.

mod account;
mod model_cache;
mod storage;
mod usage;

use crate::codex::Codex;
use crate::copilot::Copilot;
use crate::kimi_code::KimiCode;
pub(crate) use account::{Account, AccountError, OAuthProvider};

/// The variables that can hold OAuth provider credentials instead of the
/// files under `smelt_paths::auth_dir()`.
pub const CREDENTIAL_ENVS: [&str; 3] =
    [Codex::TOKENS_ENV, Copilot::TOKENS_ENV, KimiCode::TOKENS_ENV];

/// Run `$body` with the account of `$provider` as `$account`.
macro_rules! with_account {
    ($provider:expr, $account:ident => $body:expr) => {
        match $provider {
            AuthProvider::Codex => {
                let $account = Codex::account();
                $body
            }
            AuthProvider::Copilot => {
                let $account = Copilot::account();
                $body
            }
            AuthProvider::KimiCode => {
                let $account = KimiCode::account();
                $body
            }
        }
    };
}

/// Which OAuth-based provider to authenticate with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuthProvider {
    Codex,
    Copilot,
    KimiCode,
}

impl AuthProvider {
    pub fn from_provider_type(provider_type: &str) -> Option<Self> {
        match provider_type {
            "codex" => Some(Self::Codex),
            "copilot" => Some(Self::Copilot),
            "kimi-code" => Some(Self::KimiCode),
            _ => None,
        }
    }

    pub const fn provider_type(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::KimiCode => "kimi-code",
        }
    }
}

pub type AuthModelInfo = protocol::ModelMetadata;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedModelsRefreshFailure {
    Retryable(String),
    Terminal(String),
}

impl ManagedModelsRefreshFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Retryable(message) | Self::Terminal(message) => message,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedModelsRefreshOutcome {
    Fresh {
        models: Vec<AuthModelInfo>,
        cache_warning: Option<String>,
    },
    CachedFallback {
        models: Vec<AuthModelInfo>,
        failure: ManagedModelsRefreshFailure,
    },
    Unauthenticated(String),
    CredentialsChanged,
    Failed(ManagedModelsRefreshFailure),
}

/// Login method for providers that support multiple flows.
#[derive(Debug, Clone, Copy)]
pub enum LoginMethod {
    /// Opens a browser for the redirect flow (Codex only).
    Browser,
    /// Device-code flow, shown in-terminal.
    DeviceCode,
}

pub struct LoginProgress<'a> {
    pub on_prompt: &'a (dyn Fn(&str, &str) + Send + Sync),
    pub on_message: &'a (dyn Fn(&str) + Send + Sync),
}

pub async fn login(
    provider: AuthProvider,
    method: LoginMethod,
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<(), String> {
    match provider {
        AuthProvider::Codex => crate::codex::login(method, client, progress).await,
        AuthProvider::Copilot => crate::copilot::login(client, progress).await,
        AuthProvider::KimiCode => crate::kimi_code::login(client, progress).await,
    }
}

pub fn logout(provider: AuthProvider) {
    with_account!(provider, account => account.delete())
}

pub fn discard_credentials_if_current(provider: AuthProvider, expected_fingerprint: u64) {
    if credential_fingerprint(provider) == Some(expected_fingerprint) {
        logout(provider);
    }
}

/// The login's fingerprint and its cached models.
pub fn cached_model_snapshot(provider: AuthProvider) -> (Option<u64>, Vec<AuthModelInfo>) {
    with_account!(provider, account => account.model_snapshot())
}

pub fn is_logged_in(provider: AuthProvider) -> bool {
    credential_fingerprint(provider).is_some()
}

/// In-memory identity used only to invalidate stale refreshes after credentials
/// change. The hash is never logged.
pub fn credential_fingerprint(provider: AuthProvider) -> Option<u64> {
    short_fingerprint(&with_account!(provider, account => account.fingerprint())?)
}

fn short_fingerprint(fingerprint: &str) -> Option<u64> {
    u64::from_str_radix(fingerprint.get(..16)?, 16).ok()
}

/// Login identity for usage reports, independent of routine token rotation.
pub fn usage_scope(provider: AuthProvider) -> Option<String> {
    with_account!(provider, account => account.usage_scope())
}

pub async fn redeem_usage_reset(
    scope: &str,
    request_id: &str,
    client: &reqwest::Client,
) -> Result<String, String> {
    let tokens = Codex::account().fresh_tokens(client).await?;
    usage::redeem(
        &tokens,
        scope,
        request_id,
        client,
        &format!(
            "{}/wham/rate-limit-reset-credits/consume",
            crate::codex::CHATGPT_BACKEND_API_BASE
        ),
    )
    .await
}

/// A one-way hash of a provider login's identity, safe to log and cache by.
pub fn account_fingerprint(provider_type: &str, identity_kind: &str, identity: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    let mut hasher = Sha256::new();
    hasher.update(provider_type.as_bytes());
    hasher.update([0]);
    hasher.update(identity_kind.as_bytes());
    hasher.update([0]);
    hasher.update(identity.as_bytes());
    let digest = hasher.finalize();
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut fingerprint, "{byte:02x}").expect("writing to String cannot fail");
    }
    fingerprint
}

#[derive(Debug, Clone)]
pub struct AuthenticatedResponse {
    pub status: u16,
    pub body: String,
}

pub async fn authenticated_request(
    provider: AuthProvider,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    client: &reqwest::Client,
) -> Result<AuthenticatedResponse, String> {
    match provider {
        AuthProvider::Codex => codex_authenticated_request(method, path, body, client).await,
        AuthProvider::Copilot => {
            Err("authenticated Copilot requests are not supported".to_string())
        }
        AuthProvider::KimiCode => {
            crate::kimi_code::authenticated_request(method, path, body, client).await
        }
    }
}

pub async fn managed_usage(
    provider: AuthProvider,
    client: &reqwest::Client,
) -> Result<crate::usage::ManagedUsageReport, String> {
    match provider {
        AuthProvider::KimiCode => crate::kimi_code::managed_usage(client).await,
        AuthProvider::Codex => usage::codex(client).await,
        AuthProvider::Copilot => {
            Err("managed usage is not supported for this provider".to_string())
        }
    }
}

async fn codex_authenticated_request(
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    client: &reqwest::Client,
) -> Result<AuthenticatedResponse, String> {
    let tokens = Codex::account().fresh_tokens(client).await?;
    let url = format!(
        "{}{}",
        crate::codex::CHATGPT_BACKEND_API_BASE,
        authenticated_path(path)?
    );
    send_authenticated_request(client, method, url, body, |req| tokens.apply_headers(req)).await
}

pub(crate) fn authenticated_path(path: &str) -> Result<String, String> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains("://") {
        return Err("authenticated request path must be an absolute path without a scheme".into());
    }
    Ok(path.to_string())
}

pub(crate) async fn send_authenticated_request<F>(
    client: &reqwest::Client,
    method: &str,
    url: String,
    body: Option<Vec<u8>>,
    apply_auth: F,
) -> Result<AuthenticatedResponse, String>
where
    F: FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
{
    let req = match method.to_ascii_uppercase().as_str() {
        "GET" => client.get(url),
        "POST" => client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.unwrap_or_default()),
        other => return Err(format!("unsupported authenticated request method: {other}")),
    };
    let resp = apply_auth(req.header("Accept", "application/json"))
        .send()
        .await
        .map_err(|e| format!("authenticated request failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok(AuthenticatedResponse { status, body })
}

pub async fn refresh_model_info_outcome_for(
    provider: AuthProvider,
    client: &reqwest::Client,
    expected_fingerprint: u64,
) -> ManagedModelsRefreshOutcome {
    with_account!(provider, account => account.refresh_models(client, expected_fingerprint).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_test_support::http::spawn_http_response;

    #[test]
    fn authenticated_path_accepts_single_absolute_path() {
        assert_eq!(
            authenticated_path("/backend-api/me").unwrap(),
            "/backend-api/me"
        );
    }

    #[test]
    fn authenticated_path_rejects_relative_double_slash_and_scheme() {
        assert!(authenticated_path("relative").is_err());
        assert!(authenticated_path("//evil.test/path").is_err());
        assert!(authenticated_path("/https://evil.test/path").is_err());
    }

    #[tokio::test]
    async fn send_authenticated_request_sends_get_with_auth_and_accept() {
        let (url, task) = spawn_http_response("201 Created", r#"{"ok":true}"#).await;
        let url = format!("{url}/auth-test");
        let client = crate::http_client();

        let resp = send_authenticated_request(&client, "GET", url, None, |req| {
            req.header("Authorization", "Bearer test-token")
        })
        .await
        .unwrap();

        assert_eq!(resp.status, 201);
        assert_eq!(resp.body, r#"{"ok":true}"#);
        let request = task.await.unwrap();
        assert!(request.starts_with("GET /auth-test HTTP/1.1"), "{request}");
        assert!(
            request.contains("authorization: Bearer test-token"),
            "{request}"
        );
        assert!(request.contains("accept: application/json"), "{request}");
    }

    #[tokio::test]
    async fn send_authenticated_request_sends_post_body() {
        let (url, task) = spawn_http_response("201 Created", "done").await;
        let url = format!("{url}/auth-test");
        let client = crate::http_client();

        let resp =
            send_authenticated_request(&client, "POST", url, Some(b"payload".to_vec()), |req| req)
                .await
                .unwrap();

        assert_eq!(resp.status, 201);
        assert_eq!(resp.body, "done");
        let request = task.await.unwrap();
        assert!(request.starts_with("POST /auth-test HTTP/1.1"), "{request}");
        assert!(
            request.contains("content-type: application/json"),
            "{request}"
        );
        assert!(request.ends_with("payload"), "{request}");
    }

    #[tokio::test]
    async fn send_authenticated_request_rejects_unsupported_method_before_network() {
        let client = crate::http_client();
        let err = send_authenticated_request(
            &client,
            "DELETE",
            "http://127.0.0.1:9/nope".into(),
            None,
            |req| req,
        )
        .await
        .unwrap_err();

        assert!(err.contains("unsupported authenticated request method: DELETE"));
    }
}
