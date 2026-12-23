//! On-disk caches of the models each signed-in account can use.

use std::path::Path;

const SCHEMA_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct ModelCache<T> {
    schema_version: u32,
    provider_kind: String,
    fetched_at: u64,
    account_fingerprint: String,
    models: Vec<T>,
}

pub(super) fn load<T>(path: &Path, provider_kind: &str, account_fingerprint: &str) -> Vec<T>
where
    T: serde::de::DeserializeOwned,
{
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(cache) = serde_json::from_slice::<ModelCache<T>>(&data) else {
        return Vec::new();
    };
    if cache.schema_version != SCHEMA_VERSION
        || cache.provider_kind != provider_kind
        || cache.account_fingerprint != account_fingerprint
    {
        return Vec::new();
    }
    cache.models
}

pub(super) fn save<T>(
    path: &Path,
    provider_kind: &str,
    account_fingerprint: String,
    models: &[T],
) -> Result<(), String>
where
    T: serde::Serialize + Clone,
{
    let cache = ModelCache {
        schema_version: SCHEMA_VERSION,
        provider_kind: provider_kind.to_string(),
        fetched_at: crate::unix_now(),
        account_fingerprint,
        models: models.to_vec(),
    };
    let json = serde_json::to_vec_pretty(&cache).map_err(|error| error.to_string())?;
    smelt_paths::write_atomic(path, &json).map_err(|error| error.to_string())
}
