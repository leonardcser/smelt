//! The models of the accounts that the user signed in to, and of Claude Code.

use crate::config::{Config, ResolvedModel};
use crate::credentials::lookup_api_key;
use crate::{ActiveModel, ModelAvailability, ModelUnavailableReason, RuntimeState};
use protocol::ModelMetadata;
use smelt_llm::auth::{AuthProvider, ManagedModelsRefreshFailure, ManagedModelsRefreshOutcome};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedModelsStatus {
    Cached,
    Refreshing,
    Fresh,
    Degraded,
    Unauthenticated,
    Failed,
}

impl ManagedModelsStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Refreshing => "refreshing",
            Self::Fresh => "fresh",
            Self::Degraded => "degraded",
            Self::Unauthenticated => "unauthenticated",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RefreshToken {
    pub provider: AuthProvider,
    pub request_id: u64,
    pub auth_revision: u64,
    pub desired_revision: u64,
    credential_fingerprint: u64,
}

impl RefreshToken {
    pub fn credential_fingerprint(self) -> u64 {
        self.credential_fingerprint
    }
}

impl std::fmt::Debug for RefreshToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RefreshToken")
            .field("provider", &self.provider)
            .field("request_id", &self.request_id)
            .field("auth_revision", &self.auth_revision)
            .field("desired_revision", &self.desired_revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ManagedProviderModels {
    pub models: Vec<ModelMetadata>,
    pub authenticated: bool,
    pub auth_revision: u64,
    pub desired: bool,
    pub desired_revision: u64,
    pub status: ManagedModelsStatus,
    pub last_error: Option<String>,
    next_request_id: u64,
    retry_count: u8,
    retryable: bool,
    in_flight: Option<RefreshToken>,
    credential_fingerprint: Option<u64>,
    rejected_credential_fingerprint: Option<u64>,
    cache_snapshot: Vec<ModelMetadata>,
}

impl std::fmt::Debug for ManagedProviderModels {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManagedProviderModels")
            .field("models", &self.models)
            .field("authenticated", &self.authenticated)
            .field("auth_revision", &self.auth_revision)
            .field("desired", &self.desired)
            .field("desired_revision", &self.desired_revision)
            .field("status", &self.status)
            .field("last_error", &self.last_error)
            .field("in_flight", &self.in_flight)
            .finish_non_exhaustive()
    }
}

impl ManagedProviderModels {
    pub fn in_flight_request_id(&self) -> Option<u64> {
        self.in_flight.map(|token| token.request_id)
    }

    fn record_failure(
        &mut self,
        status: ManagedModelsStatus,
        failure: ManagedModelsRefreshFailure,
    ) {
        self.status = status;
        self.retryable = failure.is_retryable();
        self.retry_count = if self.retryable {
            self.retry_count.saturating_add(1)
        } else {
            0
        };
        self.last_error = Some(failure.message().to_string());
    }

    fn new(provider: AuthProvider, desired: bool, desired_revision: u64) -> Self {
        let (credential_fingerprint, mut models) = smelt_llm::auth::cached_model_snapshot(provider);
        let authenticated = credential_fingerprint.is_some();
        normalize_models(&mut models);
        let status = if authenticated {
            ManagedModelsStatus::Cached
        } else {
            ManagedModelsStatus::Unauthenticated
        };
        Self {
            cache_snapshot: models.clone(),
            models,
            authenticated,
            auth_revision: 1,
            desired,
            desired_revision,
            status,
            last_error: None,
            next_request_id: 0,
            retry_count: 0,
            retryable: false,
            in_flight: None,
            credential_fingerprint,
            rejected_credential_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedModels {
    providers: BTreeMap<AuthProvider, ManagedProviderModels>,
    /// Claude Code needs no smelt login; its executable being installed is enough.
    claude_code_installed: bool,
    /// The models Claude Code lists, cached between runs.
    claude_code_models: Vec<ModelMetadata>,
}

impl ManagedModels {
    pub fn load(config: &Config, desired_revision: u64) -> Self {
        let providers = Self::provider_kinds()
            .into_iter()
            .map(|provider| {
                let desired = has_provider(config, provider);
                (
                    provider,
                    ManagedProviderModels::new(provider, desired, desired_revision),
                )
            })
            .collect();
        let claude_code_installed = engine::claude_code::installed();
        Self {
            providers,
            claude_code_installed,
            claude_code_models: if claude_code_installed {
                engine::claude_code::cached_models()
            } else {
                Vec::new()
            },
        }
    }

    pub fn empty() -> Self {
        let providers = Self::provider_kinds()
            .into_iter()
            .map(|provider| {
                (
                    provider,
                    ManagedProviderModels {
                        models: Vec::new(),
                        authenticated: false,
                        auth_revision: 1,
                        desired: false,
                        desired_revision: 0,
                        status: ManagedModelsStatus::Unauthenticated,
                        last_error: None,
                        next_request_id: 0,
                        retry_count: 0,
                        retryable: false,
                        in_flight: None,
                        credential_fingerprint: None,
                        rejected_credential_fingerprint: None,
                        cache_snapshot: Vec::new(),
                    },
                )
            })
            .collect();
        Self {
            providers,
            claude_code_installed: false,
            claude_code_models: Vec::new(),
        }
    }

    pub fn provider(&self, provider: AuthProvider) -> &ManagedProviderModels {
        self.providers
            .get(&provider)
            .expect("every managed provider has state")
    }

    /// The credential problem that stops `model` from running, if any: a managed
    /// provider without a login, or a missing static API key.
    pub fn auth_error(&self, model: &ActiveModel) -> Option<String> {
        if let Some(provider) = AuthProvider::from_provider_type(&model.provider_type) {
            return (!self.provider(provider).authenticated)
                .then(|| format!("not logged in to managed provider {provider:?}"));
        }
        lookup_api_key(&model.api_key_env, |name| std::env::var(name))
            .err()
            .map(|error| error.message())
    }

    /// Marks the active model unavailable if its credentials are missing.
    pub fn mark_missing_credentials(&self, runtime: &mut RuntimeState) {
        let Some(active) = runtime.active_model_mut() else {
            return;
        };
        if self.auth_error(active).is_some() {
            active.availability = ModelAvailability::Unavailable {
                reason: ModelUnavailableReason::MissingCredentials,
            };
        }
    }

    pub fn apply_auth_snapshot(
        &mut self,
        provider: AuthProvider,
        fingerprint: Option<u64>,
        mut cached_models: Vec<ModelMetadata>,
    ) -> bool {
        normalize_models(&mut cached_models);
        let state = self
            .providers
            .get_mut(&provider)
            .expect("every managed provider has state");
        let rejected =
            fingerprint.is_some() && fingerprint == state.rejected_credential_fingerprint;
        let fingerprint = if rejected { None } else { fingerprint };
        if rejected {
            cached_models.clear();
        } else if fingerprint.is_some() {
            state.rejected_credential_fingerprint = None;
        }
        if state.credential_fingerprint == fingerprint {
            if state.cache_snapshot == cached_models {
                return false;
            }
            state.cache_snapshot = cached_models.clone();
            if state.models == cached_models {
                return false;
            }
            state.models = cached_models;
            state.in_flight = None;
            state.status = if state.authenticated {
                ManagedModelsStatus::Cached
            } else {
                ManagedModelsStatus::Unauthenticated
            };
            state.retry_count = 0;
            state.retryable = false;
            state.last_error = None;
            return true;
        }
        state.credential_fingerprint = fingerprint;
        state.authenticated = fingerprint.is_some();
        state.auth_revision = state.auth_revision.wrapping_add(1);
        state.cache_snapshot = cached_models.clone();
        state.models = cached_models;
        state.in_flight = None;
        state.retry_count = 0;
        state.retryable = false;
        state.last_error = None;
        state.status = if state.authenticated {
            ManagedModelsStatus::Cached
        } else {
            ManagedModelsStatus::Unauthenticated
        };
        true
    }

    pub fn sync_desired(&mut self, config: &Config, desired_revision: u64) -> bool {
        let mut changed = false;
        for provider in Self::provider_kinds() {
            let desired = has_provider(config, provider);
            let state = self
                .providers
                .get_mut(&provider)
                .expect("every managed provider has state");
            if state.desired != desired {
                state.desired = desired;
                state.desired_revision = desired_revision;
                state.in_flight = None;
                state.retry_count = 0;
                state.retryable = false;
                state.last_error = None;
                state.status = if state.authenticated {
                    ManagedModelsStatus::Cached
                } else {
                    ManagedModelsStatus::Unauthenticated
                };
                changed = true;
            }
        }
        changed
    }

    pub fn desired_revision(&self) -> u64 {
        self.providers
            .values()
            .map(|state| state.desired_revision)
            .max()
            .unwrap_or(0)
    }

    pub fn begin_refreshes(&mut self) -> Vec<RefreshToken> {
        let mut tokens = Vec::new();
        for (&provider, state) in &mut self.providers {
            if !state.desired
                || !state.authenticated
                || state.in_flight.is_some()
                || state.status != ManagedModelsStatus::Cached
            {
                continue;
            }
            state.next_request_id = state.next_request_id.wrapping_add(1);
            let token = RefreshToken {
                provider,
                request_id: state.next_request_id,
                auth_revision: state.auth_revision,
                desired_revision: state.desired_revision,
                credential_fingerprint: state
                    .credential_fingerprint
                    .expect("authenticated providers have a credential fingerprint"),
            };
            state.in_flight = Some(token);
            state.status = ManagedModelsStatus::Refreshing;
            tokens.push(token);
        }
        tokens
    }

    /// Apply a completion if it still matches the latest request identity.
    /// Returns `None` for stale work and `Some(catalog_changed)` otherwise.
    pub fn apply(
        &mut self,
        token: RefreshToken,
        outcome: ManagedModelsRefreshOutcome,
    ) -> Option<bool> {
        let state = self
            .providers
            .get_mut(&token.provider)
            .expect("every managed provider has state");
        if state.in_flight != Some(token)
            || state.auth_revision != token.auth_revision
            || state.desired_revision != token.desired_revision
            || !state.desired
        {
            return None;
        }
        let previous_models = state.models.clone();
        let previous_authenticated = state.authenticated;
        state.in_flight = None;
        match outcome {
            ManagedModelsRefreshOutcome::Fresh {
                mut models,
                cache_warning,
            } => {
                normalize_models(&mut models);
                state.models = models;
                state.retry_count = 0;
                state.retryable = false;
                if let Some(warning) = cache_warning {
                    state.status = ManagedModelsStatus::Degraded;
                    state.last_error = Some(warning);
                } else {
                    state.cache_snapshot = state.models.clone();
                    state.status = ManagedModelsStatus::Fresh;
                    state.last_error = None;
                }
            }
            ManagedModelsRefreshOutcome::CachedFallback {
                mut models,
                failure,
            } => {
                normalize_models(&mut models);
                state.cache_snapshot = models.clone();
                if state.models.is_empty() {
                    state.models = models;
                }
                state.record_failure(ManagedModelsStatus::Degraded, failure);
            }
            ManagedModelsRefreshOutcome::Unauthenticated(error) => {
                state.authenticated = false;
                state.auth_revision = state.auth_revision.wrapping_add(1);
                state.rejected_credential_fingerprint = Some(token.credential_fingerprint);
                state.credential_fingerprint = None;
                state.status = ManagedModelsStatus::Unauthenticated;
                state.retry_count = 0;
                state.retryable = false;
                state.last_error = Some(error);
            }
            ManagedModelsRefreshOutcome::CredentialsChanged => {
                state.status = ManagedModelsStatus::Cached;
                state.retry_count = 0;
                state.retryable = false;
                state.last_error = None;
            }
            ManagedModelsRefreshOutcome::Failed(failure) => {
                state.record_failure(ManagedModelsStatus::Failed, failure);
            }
        }
        Some(state.models != previous_models || state.authenticated != previous_authenticated)
    }

    pub fn retry_delay(&self, provider: AuthProvider) -> Option<std::time::Duration> {
        let state = self.provider(provider);
        if !state.retryable
            || !matches!(
                state.status,
                ManagedModelsStatus::Degraded | ManagedModelsStatus::Failed
            )
            || state.retry_count > 3
        {
            return None;
        }
        Some(std::time::Duration::from_secs(
            1_u64 << state.retry_count.saturating_sub(1),
        ))
    }

    pub fn activate_retry(
        &mut self,
        provider: AuthProvider,
        auth_revision: u64,
        desired_revision: u64,
    ) -> bool {
        let state = self
            .providers
            .get_mut(&provider)
            .expect("every managed provider has state");
        if !state.desired
            || !state.authenticated
            || state.auth_revision != auth_revision
            || state.desired_revision != desired_revision
            || !state.retryable
            || !matches!(
                state.status,
                ManagedModelsStatus::Degraded | ManagedModelsStatus::Failed
            )
        {
            return false;
        }
        state.status = ManagedModelsStatus::Cached;
        true
    }

    /// Adds the providers smelt can use without registration: logged-in OAuth
    /// providers and an installed Claude Code.
    pub fn inject_providers(&self, config: &mut Config) {
        if self.claude_code_installed && !config.has_claude_code_provider() {
            config.providers.push(crate::config::ProviderConfig {
                name: Some("claude-code".into()),
                provider_type: Some("claude-code".into()),
                api_base: None,
                api_key_env: None,
                // Until Claude Code has listed its models, offer its aliases.
                models: if self.claude_code_models.is_empty() {
                    ["sonnet", "opus", "haiku"]
                        .into_iter()
                        .map(|model| protocol::ModelConfig {
                            name: Some(model.into()),
                            ..Default::default()
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                agent: None,
            });
        }
        for provider in Self::provider_kinds() {
            if !self.provider(provider).authenticated || has_provider(config, provider) {
                continue;
            }
            let provider_type = provider.provider_type().to_string();
            let managed = match provider {
                AuthProvider::Codex => crate::config::ProviderConfig {
                    name: Some(provider_type.clone()),
                    provider_type: Some(provider_type.clone()),
                    api_base: Some(smelt_llm::codex::CODEX_API_BASE.into()),
                    api_key_env: None,
                    models: Vec::new(),
                    agent: None,
                },
                AuthProvider::Copilot => crate::config::ProviderConfig {
                    name: Some(provider_type.clone()),
                    provider_type: Some(provider_type.clone()),
                    api_base: Some(smelt_llm::copilot::DEFAULT_COPILOT_API_BASE.into()),
                    api_key_env: None,
                    models: Vec::new(),
                    agent: None,
                },
                AuthProvider::KimiCode => crate::config::ProviderConfig {
                    name: Some(provider_type.clone()),
                    provider_type: Some(provider_type),
                    api_base: Some(smelt_llm::kimi_code::API_BASE.into()),
                    api_key_env: None,
                    models: vec![protocol::ModelConfig {
                        name: Some("kimi-for-coding".into()),
                        ..Default::default()
                    }],
                    agent: None,
                },
            };
            config.providers.push(managed);
        }
    }

    pub fn inject(&self, config: &Config, models: &mut Vec<ResolvedModel>) {
        config.inject_claude_code_models(models, &self.claude_code_models);
        config.inject_acp_models(models, engine::acp::cached_models);
        for provider in Self::provider_kinds() {
            let state = self.provider(provider);
            if !state.desired || !state.authenticated {
                continue;
            }
            match provider {
                AuthProvider::Codex => config.inject_codex_models(models, &state.models),
                AuthProvider::Copilot => config.inject_copilot_models(models, &state.models),
                AuthProvider::KimiCode => config.inject_kimi_code_models(models, &state.models),
            }
        }
    }

    pub fn claude_code_installed(&self) -> bool {
        self.claude_code_installed
    }

    /// Replaces the Claude Code models. Returns whether they changed.
    pub fn set_claude_code_models(&mut self, models: Vec<ModelMetadata>) -> bool {
        if self.claude_code_models == models {
            return false;
        }
        self.claude_code_models = models;
        true
    }

    pub fn provider_kinds() -> [AuthProvider; 3] {
        [
            AuthProvider::Codex,
            AuthProvider::Copilot,
            AuthProvider::KimiCode,
        ]
    }
}

fn normalize_models(models: &mut Vec<ModelMetadata>) {
    // The provider's order carries recommendation priority. Deduplicate without
    // sorting so that priority survives cache loads and refreshes.
    let mut seen = HashSet::with_capacity(models.len());
    models.retain(|model| seen.insert(model.id.clone()));
}

fn has_provider(config: &Config, provider: AuthProvider) -> bool {
    match provider {
        AuthProvider::Codex => config.has_codex_provider(),
        AuthProvider::Copilot => config.has_copilot_provider(),
        AuthProvider::KimiCode => config.has_kimi_code_provider(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider_type: &str, api_key_env: &str) -> ActiveModel {
        ActiveModel::from_resolved(&crate::config::ResolvedModel {
            key: "p/m".into(),
            provider_name: "p".into(),
            model_name: "m".into(),
            display_name: None,
            api_base: "https://example.invalid/v1".into(),
            api_key_env: api_key_env.into(),
            provider_type: provider_type.into(),
            config: protocol::ModelConfig::default(),
            catalog: protocol::ModelCatalogMetadata::default(),
            agent: None,
        })
    }

    #[test]
    fn auth_error_is_reported_only_for_models_that_need_a_missing_key() {
        let managed = ManagedModels::empty();
        let missing = "SMELT_TEST_CREDENTIALS_MISSING_KEY_71D0A4";
        assert!(std::env::var(missing).is_err());

        assert_eq!(managed.auth_error(&model("openai-compatible", "")), None);
        let error = managed.auth_error(&model("openai-compatible", missing));
        assert!(error.is_some_and(|message| message.contains(missing)));
    }

    fn metadata(id: &str) -> ModelMetadata {
        ModelMetadata {
            id: id.into(),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            supports_reasoning: None,
            supports_fast_mode: None,
            input_modalities: None,
            catalog: protocol::ModelCatalogMetadata::default(),
        }
    }

    #[test]
    fn installed_claude_code_is_offered_unless_already_registered() {
        let mut managed = ManagedModels::empty();
        let mut config = Config::default();
        managed.inject_providers(&mut config);
        assert!(!config.has_claude_code_provider());

        managed.claude_code_installed = true;
        managed.inject_providers(&mut config);
        let models: Vec<_> = config.resolve_models();
        let names: Vec<_> = models.iter().map(|model| model.key.as_str()).collect();
        assert_eq!(
            names,
            [
                "claude-code/sonnet",
                "claude-code/opus",
                "claude-code/haiku"
            ]
        );

        managed.inject_providers(&mut config);
        assert_eq!(config.providers.len(), 1);
    }

    #[test]
    fn claude_code_models_replace_its_aliases_once_listed() {
        let mut managed = ManagedModels::empty();
        managed.claude_code_installed = true;
        let mut opus = metadata("opus");
        opus.display_name = Some("Opus 5.5".into());
        opus.catalog.resolved = Some("claude-opus-5-5".into());
        assert!(managed.set_claude_code_models(vec![opus, metadata("claude-opus-4-8")]));
        assert!(!managed.set_claude_code_models(managed.claude_code_models.clone()));

        let mut config = Config::default();
        managed.inject_providers(&mut config);
        let mut models = config.resolve_models();
        managed.inject(&config, &mut models);
        let listed: Vec<_> = models
            .iter()
            .map(|model| {
                (
                    model.key.as_str(),
                    model.display_name.as_deref(),
                    model.catalog.resolved.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                (
                    "claude-code/opus",
                    Some("Opus 5.5"),
                    Some("claude-opus-5-5")
                ),
                ("claude-code/claude-opus-4-8", None, None),
            ]
        );
    }

    fn fresh(models: Vec<ModelMetadata>) -> ManagedModelsRefreshOutcome {
        ManagedModelsRefreshOutcome::Fresh {
            models,
            cache_warning: None,
        }
    }

    fn refreshing_models() -> (ManagedModels, RefreshToken) {
        let mut managed = ManagedModels::empty();
        let state = managed
            .providers
            .get_mut(&AuthProvider::Codex)
            .expect("codex state");
        state.desired = true;
        state.authenticated = true;
        state.desired_revision = 4;
        state.status = ManagedModelsStatus::Cached;
        state.credential_fingerprint = Some(7);
        let token = managed.begin_refreshes().pop().expect("refresh token");
        (managed, token)
    }

    #[test]
    fn refresh_completion_updates_the_running_catalog() {
        let (mut managed, token) = refreshing_models();
        assert_eq!(
            managed.apply(token, fresh(vec![metadata("fresh-model")])),
            Some(true)
        );

        let config = Config {
            providers: vec![crate::config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://example.invalid".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut catalog = config.resolve_models();
        managed.inject(&config, &mut catalog);
        assert!(catalog.iter().any(|model| model.key == "codex/fresh-model"));
    }

    #[test]
    fn model_normalization_preserves_provider_priority() {
        let (mut managed, token) = refreshing_models();

        assert_eq!(
            managed.apply(
                token,
                fresh(vec![
                    metadata("recommended-model"),
                    metadata("legacy-model"),
                    metadata("recommended-model"),
                ]),
            ),
            Some(true)
        );

        assert_eq!(
            managed
                .provider(AuthProvider::Codex)
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["recommended-model", "legacy-model"]
        );
    }

    #[test]
    fn stale_refresh_cannot_regress_newer_desired_state() {
        let (mut managed, token) = refreshing_models();
        managed
            .providers
            .get_mut(&AuthProvider::Codex)
            .unwrap()
            .desired_revision = token.desired_revision.wrapping_add(1);

        assert_eq!(managed.apply(token, fresh(vec![metadata("stale")])), None);
        assert!(managed.provider(AuthProvider::Codex).models.is_empty());
    }

    #[test]
    fn stale_auth_revision_cannot_publish_after_account_change() {
        let (mut managed, token) = refreshing_models();
        managed
            .providers
            .get_mut(&AuthProvider::Codex)
            .unwrap()
            .auth_revision = token.auth_revision.wrapping_add(1);

        assert_eq!(
            managed.apply(token, fresh(vec![metadata("wrong-account")])),
            None
        );
    }

    #[test]
    fn newer_completion_wins_when_an_older_request_finishes_last() {
        let (mut managed, older) = refreshing_models();
        let removed = Config::default();
        let restored = Config {
            providers: vec![crate::config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(managed.sync_desired(&removed, 5));
        assert!(managed.sync_desired(&restored, 6));
        let newer = managed.begin_refreshes().pop().expect("newer refresh");

        assert_eq!(
            managed.apply(newer, fresh(vec![metadata("newer")])),
            Some(true)
        );
        assert_eq!(managed.apply(older, fresh(vec![metadata("older")])), None);
        assert_eq!(
            managed.provider(AuthProvider::Codex).models,
            vec![metadata("newer")]
        );
    }

    #[test]
    fn logout_and_account_change_invalidate_in_flight_results() {
        let (mut managed, old_account) = refreshing_models();
        assert!(managed.apply_auth_snapshot(AuthProvider::Codex, Some(8), vec![metadata("cache")]));
        assert_eq!(
            managed.apply(old_account, fresh(vec![metadata("wrong-account")])),
            None
        );
        let state = managed.provider(AuthProvider::Codex);
        assert_eq!(state.models, vec![metadata("cache")]);
        assert_eq!(state.auth_revision, old_account.auth_revision + 1);

        let new_account = managed
            .begin_refreshes()
            .pop()
            .expect("new account refresh");
        assert!(managed.apply_auth_snapshot(AuthProvider::Codex, None, Vec::new()));
        assert_eq!(
            managed.apply(new_account, fresh(vec![metadata("after-logout")])),
            None
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).status,
            ManagedModelsStatus::Unauthenticated
        );
    }

    #[test]
    fn fresh_models_remain_live_when_cache_persistence_fails() {
        let (mut managed, token) = refreshing_models();
        assert_eq!(
            managed.apply(
                token,
                ManagedModelsRefreshOutcome::Fresh {
                    models: vec![metadata("live")],
                    cache_warning: Some("cache is read-only".into()),
                },
            ),
            Some(true)
        );
        assert!(!managed.apply_auth_snapshot(AuthProvider::Codex, Some(7), Vec::new()));
        let state = managed.provider(AuthProvider::Codex);
        assert_eq!(state.models, vec![metadata("live")]);
        assert_eq!(state.status, ManagedModelsStatus::Degraded);
        assert_eq!(state.last_error.as_deref(), Some("cache is read-only"));
    }

    #[test]
    fn external_cache_update_for_the_same_account_becomes_live() {
        let (mut managed, token) = refreshing_models();

        assert!(managed.apply_auth_snapshot(
            AuthProvider::Codex,
            Some(7),
            vec![metadata("external")],
        ));
        assert_eq!(
            managed.provider(AuthProvider::Codex).models,
            vec![metadata("external")]
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).status,
            ManagedModelsStatus::Cached
        );
        assert_eq!(managed.apply(token, fresh(vec![metadata("stale")])), None);
    }

    #[test]
    fn fresh_empty_is_authoritative_but_failures_preserve_models() {
        let (mut managed, token) = refreshing_models();
        managed
            .providers
            .get_mut(&AuthProvider::Codex)
            .unwrap()
            .models = vec![metadata("cached")];
        assert_eq!(managed.apply(token, fresh(Vec::new())), Some(true));
        assert!(managed.provider(AuthProvider::Codex).models.is_empty());

        let state = managed.providers.get_mut(&AuthProvider::Codex).unwrap();
        state.status = ManagedModelsStatus::Cached;
        state.models = vec![metadata("retained")];
        let token = managed.begin_refreshes().pop().expect("second refresh");
        assert_eq!(
            managed.apply(
                token,
                ManagedModelsRefreshOutcome::Failed(ManagedModelsRefreshFailure::Retryable(
                    "offline".into(),
                ))
            ),
            Some(false)
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).models,
            vec![metadata("retained")]
        );

        let state = managed.providers.get_mut(&AuthProvider::Codex).unwrap();
        state.status = ManagedModelsStatus::Cached;
        let token = managed.begin_refreshes().pop().expect("fallback refresh");
        assert_eq!(
            managed.apply(
                token,
                ManagedModelsRefreshOutcome::CachedFallback {
                    models: vec![metadata("fallback")],
                    failure: ManagedModelsRefreshFailure::Retryable("temporary outage".into()),
                },
            ),
            Some(false)
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).models,
            vec![metadata("retained")],
            "cached fallback must not replace a newer in-memory catalog"
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).status,
            ManagedModelsStatus::Degraded
        );
    }

    #[test]
    fn only_retryable_refresh_failures_schedule_retries() {
        let (mut managed, token) = refreshing_models();
        assert_eq!(
            managed.apply(
                token,
                ManagedModelsRefreshOutcome::Failed(ManagedModelsRefreshFailure::Retryable(
                    "offline".into(),
                )),
            ),
            Some(false)
        );
        assert_eq!(
            managed.retry_delay(AuthProvider::Codex),
            Some(std::time::Duration::from_secs(1))
        );

        assert!(managed.activate_retry(
            AuthProvider::Codex,
            token.auth_revision,
            token.desired_revision
        ));
        let terminal_token = managed.begin_refreshes().pop().expect("terminal refresh");
        assert_eq!(
            managed.apply(
                terminal_token,
                ManagedModelsRefreshOutcome::Failed(ManagedModelsRefreshFailure::Terminal(
                    "bad request".into(),
                )),
            ),
            Some(false)
        );
        assert_eq!(managed.retry_delay(AuthProvider::Codex), None);
    }

    #[test]
    fn unauthenticated_refresh_failure_stops_retries_and_clears_authentication() {
        let (mut managed, token) = refreshing_models();

        assert_eq!(
            managed.apply(
                token,
                ManagedModelsRefreshOutcome::Unauthenticated(
                    "refresh token was revoked; run `smelt auth`".into(),
                ),
            ),
            Some(true)
        );

        let state = managed.provider(AuthProvider::Codex);
        assert!(!state.authenticated);
        assert_eq!(state.status, ManagedModelsStatus::Unauthenticated);
        assert_eq!(
            state.last_error.as_deref(),
            Some("refresh token was revoked; run `smelt auth`")
        );
        assert_eq!(managed.retry_delay(AuthProvider::Codex), None);
        assert!(managed.begin_refreshes().is_empty());

        assert!(!managed.apply_auth_snapshot(
            AuthProvider::Codex,
            Some(token.credential_fingerprint()),
            vec![metadata("rejected-cache")],
        ));
        assert!(!managed.provider(AuthProvider::Codex).authenticated);
        assert!(managed.apply_auth_snapshot(
            AuthProvider::Codex,
            Some(token.credential_fingerprint().wrapping_add(1)),
            vec![metadata("new-account-cache")],
        ));
        assert!(managed.provider(AuthProvider::Codex).authenticated);
    }

    #[test]
    fn disable_and_reenable_resets_refresh_failure_state() {
        let (mut managed, token) = refreshing_models();
        managed.apply(
            token,
            ManagedModelsRefreshOutcome::Failed(ManagedModelsRefreshFailure::Retryable(
                "offline".into(),
            )),
        );
        assert!(managed.retry_delay(AuthProvider::Codex).is_some());

        let disabled = Config::default();
        let enabled = Config {
            providers: vec![crate::config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(managed.sync_desired(&disabled, token.desired_revision + 1));
        let disabled_state = managed.provider(AuthProvider::Codex);
        assert_eq!(disabled_state.last_error, None);
        assert_eq!(managed.retry_delay(AuthProvider::Codex), None);

        assert!(managed.sync_desired(&enabled, token.desired_revision + 2));
        let next = managed
            .begin_refreshes()
            .pop()
            .expect("new desired refresh");
        assert_eq!(next.desired_revision, token.desired_revision + 2);
        assert_eq!(managed.provider(AuthProvider::Codex).last_error, None);
    }

    #[test]
    fn equal_desired_state_does_not_cancel_an_in_flight_refresh() {
        let (mut managed, token) = refreshing_models();
        let config = Config {
            providers: vec![crate::config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(!managed.sync_desired(&config, token.desired_revision + 1));
        assert_eq!(
            managed.apply(token, fresh(vec![metadata("current")])),
            Some(true)
        );
    }

    #[test]
    fn equal_fresh_metadata_does_not_report_a_catalog_change() {
        let (mut managed, token) = refreshing_models();
        managed
            .providers
            .get_mut(&AuthProvider::Codex)
            .unwrap()
            .models = vec![metadata("same")];

        assert_eq!(
            managed.apply(token, fresh(vec![metadata("same")])),
            Some(false)
        );
        assert_eq!(
            managed.provider(AuthProvider::Codex).status,
            ManagedModelsStatus::Fresh
        );
    }
}
