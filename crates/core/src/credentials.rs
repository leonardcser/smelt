//! Credential checks for the active model.

use crate::runtime_state::{ModelAvailability, ModelUnavailableReason, RuntimeState};

/// Reason an API-key env lookup failed; carries enough context for the
/// caller to surface a user-facing error.
#[derive(Debug, PartialEq, Eq)]
pub enum ApiKeyError {
    /// The env var is not set in the process environment.
    NotSet { var: String },
    /// The env var exists but its bytes are not valid Unicode.
    NotUnicode { var: String },
}

impl ApiKeyError {
    pub fn message(&self) -> String {
        match self {
            ApiKeyError::NotSet { var } => format!(
                "environment variable '{var}' is not set but is required for API authentication"
            ),
            ApiKeyError::NotUnicode { var } => format!(
                "environment variable '{var}' contains non-Unicode data and cannot be used as an API key"
            ),
        }
    }
}

/// Look up an API key value via the injected `get_env` resolver.
///
/// An empty `key_env` is treated as "no auth required" and returns an empty
/// key. Otherwise the resolver is queried; `VarError::NotPresent` and
/// `NotUnicode` map to typed errors so the dispatcher can format a stable
/// user-facing message.
///
/// The resolver indirection keeps tests off the process-global env.
pub fn lookup_api_key(
    key_env: &str,
    get_env: impl FnOnce(&str) -> Result<String, std::env::VarError>,
) -> Result<String, ApiKeyError> {
    if key_env.is_empty() {
        return Ok(String::new());
    }
    match get_env(key_env) {
        Ok(key) => Ok(key),
        Err(std::env::VarError::NotPresent) => Err(ApiKeyError::NotSet {
            var: key_env.to_string(),
        }),
        Err(std::env::VarError::NotUnicode(_)) => Err(ApiKeyError::NotUnicode {
            var: key_env.to_string(),
        }),
    }
}

/// The active model with its credentials. A model that lacked credentials
/// becomes available again once they resolve; one that still lacks them is
/// marked so.
pub fn model_target(config: &mut RuntimeState) -> Result<protocol::ModelTarget, String> {
    let active = config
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
    let api_key = lookup_api_key(&active.api_key_env, |v| std::env::var(v));
    let availability = match &api_key {
        Ok(_) => ModelAvailability::Available,
        Err(_) => ModelAvailability::Unavailable {
            reason: ModelUnavailableReason::MissingCredentials,
        },
    };
    // The credentials appeared or went away since the model was last tried.
    if api_key.is_ok() == missing_credentials {
        if let Some(current) = config.active_model_mut() {
            current.availability = availability;
            config.revision = config.revision.wrapping_add(1);
        }
    }
    api_key
        .map(|key| active.target(key))
        .map_err(|error| error.message())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_key_env_returns_empty_string_without_consulting_environment() {
        // Callers configured with no API key (e.g. local-only models) hit
        // this path; the resolver must never be invoked.
        let mut called = false;
        let out = lookup_api_key("", |_| {
            called = true;
            Ok("nope".into())
        });
        assert_eq!(out, Ok(String::new()));
        assert!(!called, "resolver should be skipped for empty key_env");
    }

    #[test]
    fn nonempty_key_env_returns_resolved_value() {
        let out = lookup_api_key("MY_KEY", |var| {
            assert_eq!(var, "MY_KEY");
            Ok("secret".into())
        });
        assert_eq!(out, Ok("secret".into()));
    }

    #[test]
    fn env_lookup_failures_map_to_errors_naming_the_var() {
        let not_set = lookup_api_key("MY_KEY", |_| Err(std::env::VarError::NotPresent));
        assert_eq!(
            not_set,
            Err(ApiKeyError::NotSet {
                var: "MY_KEY".into()
            })
        );
        let not_unicode = lookup_api_key("MY_KEY", |_| {
            Err(std::env::VarError::NotUnicode(std::ffi::OsString::new()))
        });
        assert_eq!(
            not_unicode,
            Err(ApiKeyError::NotUnicode {
                var: "MY_KEY".into()
            })
        );
    }

    #[test]
    fn not_set_error_message_names_the_missing_var() {
        let msg = ApiKeyError::NotSet {
            var: "OPENAI_API_KEY".into(),
        }
        .message();
        assert!(msg.contains("OPENAI_API_KEY"));
        assert!(msg.contains("not set"));
    }

    #[test]
    fn not_unicode_error_message_names_the_var() {
        let msg = ApiKeyError::NotUnicode {
            var: "WEIRD_KEY".into(),
        }
        .message();
        assert!(msg.contains("WEIRD_KEY"));
        assert!(msg.contains("non-Unicode"));
    }
}
