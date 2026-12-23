//! The signed-in account of one OAuth provider: its stored credentials, their
//! refresh, and the models it can use.

use super::storage::CredStore;
use super::{
    model_cache, AuthModelInfo, AuthProvider, ManagedModelsRefreshFailure,
    ManagedModelsRefreshOutcome,
};
use protocol::log;
use serde::{de::DeserializeOwned, Serialize};
use std::path::PathBuf;

/// What sets one OAuth provider apart from the others.
pub(crate) trait OAuthProvider: Sized {
    const KIND: AuthProvider;
    /// The variable that can hold the credentials instead of their file.
    const TOKENS_ENV: &'static str;
    /// The error for a request without credentials.
    const SIGNED_OUT: &'static str;

    type Tokens: Serialize + DeserializeOwned;
    type Model: Serialize + DeserializeOwned + Clone + Into<AuthModelInfo>;

    fn expires_at(tokens: &Self::Tokens) -> u64;

    fn needs_refresh(tokens: &Self::Tokens, now: u64) -> bool {
        now.saturating_add(60) >= Self::expires_at(tokens)
    }

    /// The kind and value of what identifies the account in `tokens`.
    fn identity(tokens: &Self::Tokens) -> (&'static str, &str);

    /// Login identity for usage reports.
    fn usage_scope(tokens: &Self::Tokens) -> String {
        Account::<Self>::fingerprint_of(tokens)
    }

    /// Exchange the refresh token of `stale`. What the provider leaves out
    /// comes from `stored`, the credentials on disk.
    async fn refresh(
        &self,
        client: &reqwest::Client,
        stale: &Self::Tokens,
        stored: &Self::Tokens,
        now: fn() -> u64,
    ) -> Result<Self::Tokens, AccountError>;

    fn save_error(error: String) -> AccountError {
        AccountError::Retryable(format!("failed to save tokens: {error}"))
    }

    async fn fetch_models(
        &self,
        client: &reqwest::Client,
        tokens: &Self::Tokens,
    ) -> Result<Vec<Self::Model>, AccountError>;

    /// The cached models that can still be used.
    fn usable_models(models: Vec<Self::Model>) -> Vec<Self::Model> {
        models
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountError {
    Retryable(String),
    Terminal(String),
    /// The provider needs the user to sign in again.
    Unauthenticated(String),
}

impl std::fmt::Display for AccountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(message) | Self::Terminal(message) | Self::Unauthenticated(message) => {
                formatter.write_str(message)
            }
        }
    }
}

pub(crate) struct Account<P> {
    store: CredStore,
    models_path: PathBuf,
    pub(crate) now: fn() -> u64,
    pub(crate) provider: P,
}

impl<P: OAuthProvider> Account<P> {
    pub(crate) fn new(provider: P) -> Self {
        let file = format!("{}.json", P::KIND.provider_type());
        Self {
            store: CredStore::new(smelt_paths::auth_path(&file), P::TOKENS_ENV),
            models_path: smelt_paths::model_cache_path(&file),
            now: crate::unix_now,
            provider,
        }
    }

    /// An account whose files live in `dir` and whose clock reads `now`.
    #[cfg(test)]
    pub(crate) fn in_dir(provider: P, dir: &std::path::Path, now: fn() -> u64) -> Self {
        Self {
            store: CredStore::file_only(dir.join("tokens.json")),
            models_path: dir.join("models.json"),
            now,
            provider,
        }
    }

    pub(crate) fn load(&self) -> Option<P::Tokens> {
        serde_json::from_str(&self.store.load()?).ok()
    }

    pub(crate) fn save(&self, tokens: &P::Tokens) -> Result<(), AccountError> {
        serde_json::to_string_pretty(tokens)
            .map_err(|error| error.to_string())
            .and_then(|json| self.store.save(&json))
            .map_err(P::save_error)
    }

    pub(crate) fn delete(&self) {
        self.store.delete();
    }

    /// The stored credentials, refreshed when they are about to expire.
    pub(crate) async fn tokens(&self, client: &reqwest::Client) -> Result<P::Tokens, AccountError> {
        let tokens = self
            .load()
            .ok_or_else(|| AccountError::Unauthenticated(P::SIGNED_OUT.into()))?;
        if !P::needs_refresh(&tokens, (self.now)()) {
            return Ok(tokens);
        }
        self.refresh(client, &tokens).await
    }

    /// [`tokens`](Self::tokens) for callers that only show the error.
    pub(crate) async fn fresh_tokens(&self, client: &reqwest::Client) -> Result<P::Tokens, String> {
        self.tokens(client).await.map_err(|error| error.to_string())
    }

    pub(crate) async fn refresh(
        &self,
        client: &reqwest::Client,
        stale: &P::Tokens,
    ) -> Result<P::Tokens, AccountError> {
        let stored = self.load();
        let tokens = self
            .provider
            .refresh(client, stale, stored.as_ref().unwrap_or(stale), self.now)
            .await?;
        self.save(&tokens)?;
        log::entry(
            log::Level::Debug,
            &Self::event("token_refreshed"),
            &serde_json::json!({ "expires_at": P::expires_at(&tokens) }),
        );
        Ok(tokens)
    }

    /// The hash that binds cached models to the login in `tokens`.
    pub(crate) fn fingerprint_of(tokens: &P::Tokens) -> String {
        let (kind, value) = P::identity(tokens);
        super::account_fingerprint(P::KIND.provider_type(), kind, value)
    }

    pub(crate) fn fingerprint(&self) -> Option<String> {
        self.load().map(|tokens| Self::fingerprint_of(&tokens))
    }

    pub(crate) fn usage_scope(&self) -> Option<String> {
        self.load().map(|tokens| P::usage_scope(&tokens))
    }

    pub(crate) fn cached_models(&self) -> Vec<P::Model> {
        self.fingerprint()
            .map(|fingerprint| self.cached_models_for(&fingerprint))
            .unwrap_or_default()
    }

    fn cached_models_for(&self, fingerprint: &str) -> Vec<P::Model> {
        P::usable_models(model_cache::load(
            &self.models_path,
            P::KIND.provider_type(),
            fingerprint,
        ))
    }

    /// The short fingerprint of the login with its cached models.
    pub(crate) fn model_snapshot(&self) -> (Option<u64>, Vec<AuthModelInfo>) {
        let Some(fingerprint) = self.fingerprint() else {
            return (None, Vec::new());
        };
        let models = self.cached_models_for(&fingerprint);
        (
            super::short_fingerprint(&fingerprint),
            models.into_iter().map(Into::into).collect(),
        )
    }

    fn save_models(&self, fingerprint: String, models: &[P::Model]) -> Result<(), String> {
        model_cache::save(
            &self.models_path,
            P::KIND.provider_type(),
            fingerprint,
            models,
        )
    }

    /// Cache the models the login in `tokens` can use. A failure is logged.
    pub(crate) fn cache_models(&self, tokens: &P::Tokens, models: &[P::Model]) {
        if let Err(error) = self.save_models(Self::fingerprint_of(tokens), models) {
            log::entry(
                log::Level::Warn,
                &Self::event("models_cache_write_failed"),
                &serde_json::json!({ "error": error }),
            );
        }
    }

    /// Fetch and cache the models of the login `expected` identifies.
    pub(crate) async fn refresh_models(
        &self,
        client: &reqwest::Client,
        expected: u64,
    ) -> ManagedModelsRefreshOutcome {
        if self.current_fingerprint(expected).is_none() {
            return ManagedModelsRefreshOutcome::CredentialsChanged;
        }
        let fetched = match self.tokens(client).await {
            Ok(tokens) => self.provider.fetch_models(client, &tokens).await,
            Err(error) => Err(error),
        };
        self.finish_models_refresh(expected, fetched)
    }

    fn finish_models_refresh(
        &self,
        expected: u64,
        fetched: Result<Vec<P::Model>, AccountError>,
    ) -> ManagedModelsRefreshOutcome {
        let Some(fingerprint) = self.current_fingerprint(expected) else {
            return ManagedModelsRefreshOutcome::CredentialsChanged;
        };
        let failure = match fetched {
            Ok(models) => {
                return ManagedModelsRefreshOutcome::Fresh {
                    cache_warning: self.save_models(fingerprint, &models).err(),
                    models: models.into_iter().map(Into::into).collect(),
                };
            }
            Err(AccountError::Unauthenticated(message)) => {
                return ManagedModelsRefreshOutcome::Unauthenticated(format!(
                    "{message}; run `smelt auth` to sign in again"
                ));
            }
            Err(AccountError::Retryable(message)) => {
                ManagedModelsRefreshFailure::Retryable(message)
            }
            Err(AccountError::Terminal(message)) => ManagedModelsRefreshFailure::Terminal(message),
        };
        let models = self.cached_models_for(&fingerprint);
        if models.is_empty() {
            ManagedModelsRefreshOutcome::Failed(failure)
        } else {
            ManagedModelsRefreshOutcome::CachedFallback {
                models: models.into_iter().map(Into::into).collect(),
                failure,
            }
        }
    }

    /// The full fingerprint of the stored login while it is still `expected`.
    fn current_fingerprint(&self, expected: u64) -> Option<String> {
        self.fingerprint()
            .filter(|fingerprint| super::short_fingerprint(fingerprint) == Some(expected))
    }

    fn event(name: &str) -> String {
        format!("{}_{name}", P::KIND.provider_type().replace('-', "_"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copilot::{Copilot, CopilotModel, CopilotTokens};

    fn signed_in(dir: &std::path::Path) -> Account<Copilot> {
        let account = Account::in_dir(Copilot::new("http://127.0.0.1:9".into()), dir, || 1_000);
        account
            .save(&CopilotTokens {
                refresh_token: "refresh".into(),
                access_token: "access".into(),
                expires_at: 9_000,
                api_base: "http://127.0.0.1:9".into(),
                last_refresh: 0,
            })
            .unwrap();
        account
    }

    fn models() -> Vec<CopilotModel> {
        crate::copilot::parse_models_response(&serde_json::json!({"data": [{
            "id": "account-model",
            "policy": {"state": "enabled"}
        }]}))
        .unwrap()
    }

    fn current(account: &Account<Copilot>) -> u64 {
        account.model_snapshot().0.unwrap()
    }

    #[test]
    fn changed_credentials_prevent_a_stale_refresh_from_writing_cache() {
        let dir = tempfile::tempdir().unwrap();
        let account = signed_in(dir.path());
        let expected = current(&account).wrapping_add(1);

        let outcome = account.finish_models_refresh(expected, Ok(models()));

        assert_eq!(outcome, ManagedModelsRefreshOutcome::CredentialsChanged);
        assert!(!account.models_path.exists());
    }

    #[test]
    fn failed_refresh_falls_back_to_the_models_cached_for_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let account = signed_in(dir.path());
        let expected = current(&account);
        let fail = || Err(AccountError::Retryable("offline".into()));
        let failure = ManagedModelsRefreshFailure::Retryable("offline".into());

        assert_eq!(
            account.finish_models_refresh(expected, fail()),
            ManagedModelsRefreshOutcome::Failed(failure.clone())
        );
        assert!(matches!(
            account.finish_models_refresh(expected, Ok(models())),
            ManagedModelsRefreshOutcome::Fresh {
                cache_warning: None,
                ..
            }
        ));
        assert_eq!(
            account.finish_models_refresh(expected, fail()),
            ManagedModelsRefreshOutcome::CachedFallback {
                models: models().into_iter().map(Into::into).collect(),
                failure,
            }
        );
    }

    #[test]
    fn model_cache_is_bound_to_the_signed_in_account() {
        let dir = tempfile::tempdir().unwrap();
        let account = signed_in(dir.path());
        let mut tokens = account.load().unwrap();
        account.cache_models(&tokens, &models());
        assert_eq!(account.cached_models().len(), 1);

        tokens.refresh_token = "another-account".into();
        account.save(&tokens).unwrap();
        assert!(account.cached_models().is_empty());
    }

    #[test]
    fn model_cache_without_an_account_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let account = signed_in(dir.path());
        std::fs::write(&account.models_path, serde_json::to_vec(&models()).unwrap()).unwrap();
        assert!(account.cached_models().is_empty());
    }
}
