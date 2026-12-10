//! Token usage a request reports, priced for its model.

use protocol::{EngineEvent, ModelTarget, TokenUsage};

/// The `TokenUsage` event for `usage` on `target`, with its cost when the
/// model's pricing is known. `background` marks requests outside the turn.
pub(crate) fn usage_event(
    target: &ModelTarget,
    usage: TokenUsage,
    tokens_per_sec: Option<f64>,
    background: bool,
) -> EngineEvent {
    let resolved = smelt_llm::resolve_pricing(
        &target.model,
        &target.provider_type,
        &target.api_base,
        &target.config,
    );
    let cost = resolved.pricing.cost(&usage);
    EngineEvent::TokenUsage {
        usage,
        model: target.model.clone(),
        tokens_per_sec,
        cost_usd: if cost > 0.0 { Some(cost) } else { None },
        background,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::model_target;
    use protocol::ModelConfig;

    #[test]
    fn usage_event_carries_cost_when_pricing_resolves() {
        let target = ModelTarget {
            model: "model-x".into(),
            config: ModelConfig {
                input_cost: Some(5.0),
                output_cost: Some(10.0),
                ..Default::default()
            },
            ..model_target()
        };
        let usage = TokenUsage {
            context_tokens: Some(1_500_000),
            prompt_tokens: Some(1_000_000),
            completion_tokens: Some(500_000),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
        };
        match usage_event(&target, usage, Some(50.0), false) {
            EngineEvent::TokenUsage {
                cost_usd,
                tokens_per_sec,
                background,
                ..
            } => {
                assert!(cost_usd.is_some());
                assert_eq!(tokens_per_sec, Some(50.0));
                assert!(!background);
            }
            _ => panic!("expected TokenUsage"),
        }
    }

    #[test]
    fn usage_event_has_no_cost_when_pricing_is_zero() {
        let target = ModelTarget {
            provider_type: "openai-compatible".into(),
            provider: "openai-compatible".into(),
            config: ModelConfig::default(),
            ..model_target()
        };
        match usage_event(&target, TokenUsage::default(), None, false) {
            EngineEvent::TokenUsage { cost_usd, .. } => assert!(cost_usd.is_none()),
            _ => panic!("expected TokenUsage"),
        }
    }

    #[test]
    fn usage_event_can_mark_background_requests() {
        match usage_event(&model_target(), TokenUsage::default(), None, true) {
            EngineEvent::TokenUsage {
                background,
                tokens_per_sec,
                ..
            } => {
                assert!(background);
                assert!(tokens_per_sec.is_none());
            }
            _ => panic!("expected TokenUsage"),
        }
    }
}
