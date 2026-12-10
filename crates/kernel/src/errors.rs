//! How a turn reads provider failures.

use protocol::EngineAskErrorKind;
use smelt_llm::ProviderError;

/// The stable kind of a provider error, as hosts report it.
pub(crate) fn classify_provider_error(e: &ProviderError) -> EngineAskErrorKind {
    match e {
        ProviderError::Cancelled => EngineAskErrorKind::Cancelled,
        ProviderError::QuotaExceeded { .. } => EngineAskErrorKind::Quota,
        ProviderError::CyberPolicy { .. } => EngineAskErrorKind::CyberPolicy,
        ProviderError::Network(_) | ProviderError::Stream(_) => EngineAskErrorKind::Network,
        ProviderError::RateLimited { .. } => EngineAskErrorKind::RateLimited,
        ProviderError::Server { .. } => {
            if is_context_window_error(e) {
                EngineAskErrorKind::ContextWindow
            } else {
                EngineAskErrorKind::Network
            }
        }
        ProviderError::MalformedResponse { .. } => EngineAskErrorKind::InvalidResponse,
        ProviderError::InvalidResponse(_) => {
            if is_context_window_error(e) {
                EngineAskErrorKind::ContextWindow
            } else {
                EngineAskErrorKind::InvalidResponse
            }
        }
        ProviderError::Auth(_) | ProviderError::NotFound(_) | ProviderError::MaxRetries => {
            EngineAskErrorKind::Other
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

        assert_eq!(
            classify_provider_error(&err),
            EngineAskErrorKind::CyberPolicy
        );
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
            EngineAskErrorKind::InvalidResponse
        );
    }

    #[test]
    fn classify_provider_error_detects_kimi_model_token_limit() {
        let err = ProviderError::InvalidResponse(
            r#"{"error":{"type":"invalid_request_error","message":"Invalid request: Your request exceeded model token limit: 262144 (requested: 264866)"},"type":"error"}"#.into(),
        );

        assert_eq!(
            classify_provider_error(&err),
            EngineAskErrorKind::ContextWindow
        );
    }
}
