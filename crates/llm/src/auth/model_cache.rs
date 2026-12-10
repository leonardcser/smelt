//! On-disk caches of the models each signed-in account can use.

use std::path::Path;

const MANAGED_MODEL_CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ManagedModelRefreshError {
    Retryable(String),
    Terminal(String),
    Unauthenticated(String),
}

impl ManagedModelRefreshError {
    pub(crate) fn retryable(message: impl Into<String>) -> Self {
        Self::Retryable(message.into())
    }

    pub(crate) fn terminal(message: impl Into<String>) -> Self {
        Self::Terminal(message.into())
    }

    pub(crate) fn unauthenticated(message: impl Into<String>) -> Self {
        Self::Unauthenticated(message.into())
    }

    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Retryable(message) | Self::Terminal(message) | Self::Unauthenticated(message) => {
                message
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ManagedModelCache<T> {
    schema_version: u32,
    provider_kind: String,
    fetched_at: u64,
    account_fingerprint: String,
    models: Vec<T>,
}

pub(crate) fn load_managed_model_cache<T>(
    path: &Path,
    provider_kind: &str,
    account_fingerprint: &str,
) -> Vec<T>
where
    T: serde::de::DeserializeOwned,
{
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(cache) = serde_json::from_slice::<ManagedModelCache<T>>(&data) else {
        return Vec::new();
    };
    if cache.schema_version != MANAGED_MODEL_CACHE_SCHEMA_VERSION
        || cache.provider_kind != provider_kind
        || cache.account_fingerprint != account_fingerprint
    {
        return Vec::new();
    }
    cache.models
}

pub(crate) fn save_managed_model_cache<T>(
    path: &Path,
    provider_kind: &str,
    account_fingerprint: String,
    models: &[T],
) -> Result<(), String>
where
    T: serde::Serialize + Clone,
{
    let cache = ManagedModelCache {
        schema_version: MANAGED_MODEL_CACHE_SCHEMA_VERSION,
        provider_kind: provider_kind.to_string(),
        fetched_at: crate::unix_now(),
        account_fingerprint,
        models: models.to_vec(),
    };
    let json = serde_json::to_vec_pretty(&cache).map_err(|error| error.to_string())?;
    smelt_paths::write_atomic(path, &json).map_err(|error| error.to_string())
}
