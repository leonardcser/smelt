//! OAuth accounts for managed providers: login and logout, stored
//! credentials, cached model lists, and subscription usage.

pub(crate) mod codex;
pub(crate) mod copilot;
pub(crate) mod kimi_code;
mod model_cache;
mod storage;
mod usage;

/// The variables that can hold OAuth provider credentials instead of the
/// files under `smelt_paths::auth_dir()`.
pub const CREDENTIAL_ENVS: [&str; 3] = [
    codex::CODEX_TOKENS_ENV,
    copilot::COPILOT_TOKENS_ENV,
    kimi_code::TOKENS_ENV,
];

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

#[derive(Debug, Default, Clone)]
pub struct LoginDetails {
    pub account_id: Option<String>,
    pub api_base: Option<String>,
    pub expires_at: Option<String>,
}

pub async fn login(
    provider: AuthProvider,
    method: LoginMethod,
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<LoginDetails, String> {
    match provider {
        AuthProvider::Codex => codex_login(method, client, progress).await,
        AuthProvider::Copilot => copilot_login(client, progress).await,
        AuthProvider::KimiCode => kimi_code_login(client, progress).await,
    }
}

pub fn logout(provider: AuthProvider) {
    match provider {
        AuthProvider::Codex => codex::delete_tokens(),
        AuthProvider::Copilot => copilot::delete_tokens(),
        AuthProvider::KimiCode => kimi_code::logout(),
    }
}

pub fn discard_credentials_if_current(provider: AuthProvider, expected_fingerprint: u64) {
    if credential_fingerprint(provider) == Some(expected_fingerprint) {
        logout(provider);
    }
}

/// Return cached model identifiers for a provider (Codex slug, Copilot id).
pub fn cached_models(kind: AuthProvider) -> Vec<String> {
    cached_model_info(kind)
        .into_iter()
        .map(|model| model.id)
        .collect()
}

pub fn cached_model_info(kind: AuthProvider) -> Vec<AuthModelInfo> {
    cached_model_snapshot(kind).1
}

pub fn cached_model_snapshot(kind: AuthProvider) -> (Option<u64>, Vec<AuthModelInfo>) {
    let Some(account_fingerprint) = model_cache_account_fingerprint(kind) else {
        return (None, Vec::new());
    };
    (
        short_fingerprint(&account_fingerprint),
        cached_model_info_for(kind, &account_fingerprint),
    )
}

fn cached_model_info_for(kind: AuthProvider, account_fingerprint: &str) -> Vec<AuthModelInfo> {
    match kind {
        AuthProvider::Codex => codex::load_cached_models_for(account_fingerprint)
            .into_iter()
            .map(Into::into)
            .collect(),
        AuthProvider::Copilot => copilot::load_cached_models_for(account_fingerprint)
            .into_iter()
            .map(Into::into)
            .collect(),
        AuthProvider::KimiCode => kimi_code::load_cached_model_info_for(account_fingerprint)
            .into_iter()
            .map(Into::into)
            .collect(),
    }
}

pub fn is_logged_in(provider: AuthProvider) -> bool {
    credential_fingerprint(provider).is_some()
}

/// In-memory identity used only to invalidate stale refreshes after credentials
/// change. The hash is never logged.
pub fn credential_fingerprint(provider: AuthProvider) -> Option<u64> {
    let fingerprint = model_cache_account_fingerprint(provider)?;
    short_fingerprint(&fingerprint)
}

fn short_fingerprint(fingerprint: &str) -> Option<u64> {
    u64::from_str_radix(fingerprint.get(..16)?, 16).ok()
}

pub(crate) fn model_cache_account_fingerprint(provider: AuthProvider) -> Option<String> {
    match provider {
        AuthProvider::Codex => {
            let tokens = codex::load_tokens()?;
            Some(codex_account_scope(&tokens))
        }
        AuthProvider::Copilot => {
            let tokens = copilot::load_tokens()?;
            Some(model_cache_fingerprint(
                provider,
                "refresh_token",
                &tokens.refresh_token,
            ))
        }
        AuthProvider::KimiCode => {
            let tokens = kimi_code::load_tokens()?;
            Some(model_cache_fingerprint(
                provider,
                "refresh_token",
                &tokens.refresh_token,
            ))
        }
    }
}

/// Login identity for usage reports, independent of routine token rotation.
pub fn usage_scope(provider: AuthProvider) -> Option<String> {
    match provider {
        AuthProvider::KimiCode => {
            kimi_code::load_tokens().map(|tokens| kimi_code::account_scope(&tokens))
        }
        _ => model_cache_account_fingerprint(provider),
    }
}

fn codex_account_scope(tokens: &crate::codex::CodexTokens) -> String {
    match &tokens.account_id {
        Some(account_id) => model_cache_fingerprint(AuthProvider::Codex, "account_id", account_id),
        None => {
            model_cache_fingerprint(AuthProvider::Codex, "refresh_token", &tokens.refresh_token)
        }
    }
}

pub async fn redeem_usage_reset(
    scope: &str,
    request_id: &str,
    client: &reqwest::Client,
) -> Result<String, String> {
    let tokens = codex::ensure_access_token_full(client).await?;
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

pub(crate) fn model_cache_fingerprint(
    provider: AuthProvider,
    identity_kind: &str,
    identity: &str,
) -> String {
    account_fingerprint(provider.provider_type(), identity_kind, identity)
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
            kimi_code::authenticated_request(method, path, body, client).await
        }
    }
}

pub async fn managed_usage(
    provider: AuthProvider,
    client: &reqwest::Client,
) -> Result<crate::usage::ManagedUsageReport, String> {
    match provider {
        AuthProvider::KimiCode => kimi_code::managed_usage(client).await,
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
    let tokens = codex::ensure_access_token_full(client).await?;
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
    kind: AuthProvider,
    client: &reqwest::Client,
    expected_fingerprint: u64,
) -> ManagedModelsRefreshOutcome {
    if credential_fingerprint(kind) != Some(expected_fingerprint) {
        return ManagedModelsRefreshOutcome::CredentialsChanged;
    }
    match kind {
        AuthProvider::Codex => match codex::fetch_models_fresh(client).await {
            Ok(models) => finish_model_refresh(
                kind,
                expected_fingerprint,
                models,
                codex::save_models_cache_for,
            ),
            Err(error) => model_refresh_failure(
                kind,
                expected_fingerprint,
                model_cache::ManagedModelRefreshError::retryable(error),
            ),
        },
        AuthProvider::Copilot => match copilot::fetch_models_fresh(client).await {
            Ok(models) => finish_model_refresh(
                kind,
                expected_fingerprint,
                models,
                copilot::save_models_cache_for,
            ),
            Err(error) => model_refresh_failure(
                kind,
                expected_fingerprint,
                model_cache::ManagedModelRefreshError::retryable(error),
            ),
        },
        AuthProvider::KimiCode => match kimi_code::fetch_models_fresh(client).await {
            Ok(models) => finish_model_refresh(
                kind,
                expected_fingerprint,
                models,
                kimi_code::save_models_cache_for,
            ),
            Err(error) => model_refresh_failure(kind, expected_fingerprint, error),
        },
    }
}

fn finish_model_refresh<T>(
    kind: AuthProvider,
    expected_fingerprint: u64,
    models: Vec<T>,
    save: impl FnOnce(String, &[T]) -> Result<(), String>,
) -> ManagedModelsRefreshOutcome
where
    T: Into<AuthModelInfo>,
{
    let Some(account_fingerprint) = model_cache_account_fingerprint(kind) else {
        return ManagedModelsRefreshOutcome::CredentialsChanged;
    };
    if short_fingerprint(&account_fingerprint) != Some(expected_fingerprint) {
        return ManagedModelsRefreshOutcome::CredentialsChanged;
    }
    let cache_warning = save(account_fingerprint, &models).err();
    ManagedModelsRefreshOutcome::Fresh {
        models: models.into_iter().map(Into::into).collect(),
        cache_warning,
    }
}

fn model_refresh_failure(
    kind: AuthProvider,
    expected_fingerprint: u64,
    error: model_cache::ManagedModelRefreshError,
) -> ManagedModelsRefreshOutcome {
    let Some(account_fingerprint) = model_cache_account_fingerprint(kind) else {
        return ManagedModelsRefreshOutcome::CredentialsChanged;
    };
    if short_fingerprint(&account_fingerprint) != Some(expected_fingerprint) {
        return ManagedModelsRefreshOutcome::CredentialsChanged;
    }
    let failure = match error {
        model_cache::ManagedModelRefreshError::Retryable(message) => {
            ManagedModelsRefreshFailure::Retryable(message)
        }
        model_cache::ManagedModelRefreshError::Terminal(message) => {
            ManagedModelsRefreshFailure::Terminal(message)
        }
        model_cache::ManagedModelRefreshError::Unauthenticated(message) => {
            return ManagedModelsRefreshOutcome::Unauthenticated(message);
        }
    };
    let models = cached_model_info_for(kind, &account_fingerprint);
    if models.is_empty() {
        ManagedModelsRefreshOutcome::Failed(failure)
    } else {
        ManagedModelsRefreshOutcome::CachedFallback { models, failure }
    }
}

async fn codex_login(
    method: LoginMethod,
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<LoginDetails, String> {
    let tokens = match method {
        LoginMethod::Browser => codex::browser_login(client, progress).await?,
        LoginMethod::DeviceCode => codex::device_code_login(client, progress).await?,
    };
    Ok(LoginDetails {
        account_id: tokens.account_id,
        ..Default::default()
    })
}

async fn copilot_login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<LoginDetails, String> {
    let tokens = copilot::device_code_login(client, progress).await?;
    Ok(LoginDetails {
        api_base: Some(tokens.api_base),
        expires_at: Some(tokens.expires_at.to_string()),
        ..Default::default()
    })
}

async fn kimi_code_login(
    client: &reqwest::Client,
    progress: &LoginProgress<'_>,
) -> Result<LoginDetails, String> {
    let tokens = kimi_code::login(client, progress).await?;
    Ok(LoginDetails {
        api_base: Some(kimi_code::api_base()),
        expires_at: Some(tokens.expires_at.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn changed_credentials_prevent_a_stale_refresh_from_writing_cache() {
        let current = credential_fingerprint(AuthProvider::Codex);
        let expected = current.unwrap_or(0).wrapping_add(1);
        let cache_written = std::cell::Cell::new(false);

        let outcome = finish_model_refresh(
            AuthProvider::Codex,
            expected,
            Vec::<protocol::ModelMetadata>::new(),
            |_, _| {
                cache_written.set(true);
                Ok(())
            },
        );

        assert_eq!(outcome, ManagedModelsRefreshOutcome::CredentialsChanged);
        assert!(!cache_written.get());
    }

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

    async fn spawn_one_response(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            loop {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let req = String::from_utf8_lossy(&buf);
                let Some((headers, body)) = req.split_once("\r\n\r\n") else {
                    continue;
                };
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or(0);
                if body.len() >= content_len {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            req
        });
        (format!("http://{addr}/auth-test"), task)
    }

    #[tokio::test]
    async fn send_authenticated_request_sends_get_with_auth_and_accept() {
        let (url, task) = spawn_one_response(r#"{"ok":true}"#).await;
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
        let (url, task) = spawn_one_response("done").await;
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
