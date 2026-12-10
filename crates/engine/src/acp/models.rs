//! The models each ACP provider's agent offered in its last session. An
//! agent lists them only once a session starts, so smelt keeps the list to
//! show it before then.

use protocol::ModelMetadata;
use std::path::PathBuf;

fn cache_path(provider: &str) -> PathBuf {
    let name: String = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    smelt_paths::model_cache_path(&format!("acp-{name}.json"))
}

/// The models `provider`'s agent offered last; empty before its first session.
pub fn cached(provider: &str) -> Vec<ModelMetadata> {
    std::fs::read(cache_path(provider))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Keeps `models` for `provider`. Returns whether they changed.
pub(super) fn record(provider: &str, models: &[ModelMetadata]) -> bool {
    if models.is_empty() || cached(provider) == models {
        return false;
    }
    serde_json::to_vec(models)
        .ok()
        .is_some_and(|bytes| smelt_paths::write_atomic(&cache_path(provider), &bytes).is_ok())
}
