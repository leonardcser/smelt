//! How a turn reads provider failures.

use protocol::{ModelError, ModelErrorKind};
use smelt_llm::{Ending, ProviderError};

/// A provider can return valid text or complete tool arguments even when
/// the response as a whole was cut short.
pub(crate) fn require_complete(ending: Ending) -> Result<(), ModelError> {
    if ending == Ending::OutputLimit {
        return Err(ModelError {
            kind: ModelErrorKind::InvalidResponse,
            message: "Response incomplete: provider reached the output token limit.".into(),
        });
    }
    Ok(())
}

/// The stable kind of a provider error, as hosts report it.
pub(crate) fn classify_provider_error(e: &ProviderError) -> ModelErrorKind {
    match e {
        ProviderError::Cancelled => ModelErrorKind::Cancelled,
        ProviderError::QuotaExceeded { .. } => ModelErrorKind::Quota,
        ProviderError::CyberPolicy { .. } => ModelErrorKind::CyberPolicy,
        ProviderError::Network(_) | ProviderError::Stream(_) => ModelErrorKind::Network,
        ProviderError::RateLimited { .. } => ModelErrorKind::RateLimited,
        _ if e.is_context_window() => ModelErrorKind::ContextWindow,
        ProviderError::Server { .. } => ModelErrorKind::Network,
        ProviderError::ContextWindow(_) => ModelErrorKind::ContextWindow,
        ProviderError::MalformedResponse { .. } | ProviderError::InvalidResponse(_) => {
            ModelErrorKind::InvalidResponse
        }
        ProviderError::Auth(_) | ProviderError::NotFound(_) => ModelErrorKind::Other,
    }
}

pub(crate) fn provider_retry_at_ms(e: &ProviderError) -> Option<u64> {
    match e {
        ProviderError::RateLimited { resets_at } => {
            resets_at.map(|epoch| epoch.saturating_mul(1000))
        }
        ProviderError::QuotaExceeded { resets_at, .. } => {
            resets_at.map(|epoch| epoch.saturating_mul(1000))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_provider_error_preserves_cyber_policy() {
        let err = ProviderError::CyberPolicy {
            message: "flagged".into(),
        };

        assert_eq!(classify_provider_error(&err), ModelErrorKind::CyberPolicy);
    }

    #[test]
    fn malformed_responses_do_not_trigger_context_limit_recovery() {
        let error = ProviderError::MalformedResponse {
            issue: "context_length_exceeded in malformed metadata".into(),
            finish_reason: Some("length".into()),
            stop_reason: None,
            system_fingerprint: None,
            usage: Box::default(),
        };
        assert!(!error.is_context_window());
        assert_eq!(
            classify_provider_error(&error),
            ModelErrorKind::InvalidResponse
        );
    }

    #[test]
    fn classify_provider_error_detects_kimi_model_token_limit() {
        let err = ProviderError::InvalidResponse(
            r#"{"error":{"type":"invalid_request_error","message":"Invalid request: Your request exceeded model token limit: 262144 (requested: 264866)"},"type":"error"}"#.into(),
        );

        assert_eq!(classify_provider_error(&err), ModelErrorKind::ContextWindow);
    }
}
