//! The model a turn runs on.

use crate::runtime::Core;
use crate::{ModelAvailability, ModelUnavailableReason};

/// The active model with its credentials. A model that lacked credentials
/// becomes available again once they resolve; one that still lacks them is
/// marked so.
pub fn target(core: &mut Core) -> Result<protocol::ModelTarget, String> {
    let active = core
        .config
        .active_model()
        .cloned()
        .ok_or("no model is available; configure a provider or wait for model refresh")?;
    let missing_credentials = matches!(
        active.availability,
        ModelAvailability::Unavailable {
            reason: ModelUnavailableReason::MissingCredentials,
        }
    );
    if matches!(active.availability, ModelAvailability::Unavailable { .. }) && !missing_credentials
    {
        return Err(format!("model '{}' is unavailable", active.key));
    }
    let api_key = crate::credentials::lookup_api_key(&active.api_key_env, |v| std::env::var(v));
    let availability = match &api_key {
        Ok(_) => ModelAvailability::Available,
        Err(_) => ModelAvailability::Unavailable {
            reason: ModelUnavailableReason::MissingCredentials,
        },
    };
    // The credentials appeared or went away since the model was last tried.
    if api_key.is_ok() == missing_credentials {
        if let Some(current) = core.config.active_model_mut() {
            current.availability = availability;
            core.config.revision = core.config.revision.wrapping_add(1);
        }
    }
    api_key
        .map(|key| active.target(key))
        .map_err(|error| error.message())
}

/// How the backend of `provider_type` receives a turn's history.
pub fn history_form(provider_type: &str) -> smelt_session::live::TurnHistoryForm {
    if smelt_llm::BackendKind::is_agent(provider_type) {
        smelt_session::live::TurnHistoryForm::Identity
    } else {
        smelt_session::live::TurnHistoryForm::Items
    }
}
