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
        ProviderError::Server { .. } => {
            if is_context_window_error(e) {
                ModelErrorKind::ContextWindow
            } else {
                ModelErrorKind::Network
            }
        }
        ProviderError::ContextWindow(_) => ModelErrorKind::ContextWindow,
        ProviderError::MalformedResponse { .. } => ModelErrorKind::InvalidResponse,
        ProviderError::InvalidResponse(_) => {
            if is_context_window_error(e) {
                ModelErrorKind::ContextWindow
            } else {
                ModelErrorKind::InvalidResponse
            }
        }
        ProviderError::Auth(_) | ProviderError::NotFound(_) | ProviderError::MaxRetries => {
            ModelErrorKind::Other
        }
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

/// True when the error indicates the model's context window was exceeded.
pub(crate) fn is_context_window_error(e: &ProviderError) -> bool {
    let body = match e {
        ProviderError::ContextWindow(_) => return true,
        ProviderError::InvalidResponse(b) => b.as_str(),
        ProviderError::Server { body, .. } => body.as_str(),
        _ => return false,
    };
    let lower = body.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("maximum context")
        || lower.contains("prompt is too long")
        || lower.contains("prompt too long")
        || lower.contains("too many tokens")
        || lower.contains("model token limit")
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
        assert!(!is_context_window_error(&error));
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
