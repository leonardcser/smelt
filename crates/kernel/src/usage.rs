//! Token usage a request reports, priced for its model.

use crate::{Events, Hooks, RequestAttempt, RequestPurpose};
use protocol::{ModelTarget, TokenUsage, TurnEvent};
use smelt_llm::ProviderError;

/// The provider calls back through a shared `Fn` for every completed
/// attempt, including retries. Never hold the lock while invoking user code.
#[derive(Default)]
pub(crate) struct Accounting(std::sync::Mutex<Totals>);

#[derive(Default)]
pub(crate) struct Totals {
    pub attempts: usize,
    pub usage: TokenUsage,
}

impl Accounting {
    pub fn record(&self, attempt: RequestAttempt<'_>, hooks: &dyn Hooks, events: Events<'_>) {
        let mut totals = self.0.lock().unwrap();
        totals.attempts += 1;
        match attempt.info.result {
            Ok(response) => totals.usage.accumulate(&response.usage),
            Err(ProviderError::MalformedResponse { usage, .. }) => totals.usage.accumulate(usage),
            Err(_) => {}
        }
        drop(totals);
        if let Err(ProviderError::MalformedResponse { usage, .. }) = attempt.info.result {
            if usage.has_any() {
                let background = matches!(attempt.purpose, RequestPurpose::Ask { .. });
                events(usage_event(
                    attempt.model,
                    usage.as_ref().clone(),
                    None,
                    background,
                ));
            }
        }
        hooks.on_request_attempt(&attempt);
    }

    pub fn finish(self) -> Totals {
        self.0.into_inner().unwrap()
    }
}

/// The `TokenUsage` event for `usage` on `target`, with its cost when the
/// model's pricing is known. `background` marks requests outside the turn.
pub(crate) fn usage_event(
    target: &ModelTarget,
    usage: TokenUsage,
    tokens_per_sec: Option<f64>,
    background: bool,
) -> TurnEvent {
    let resolved = smelt_llm::resolve_pricing(
        &target.model,
        &target.provider_type,
        &target.api_base,
        &target.config,
    );
    let cost = resolved.pricing.cost(&usage);
    TurnEvent::TokenUsage(protocol::RequestUsage {
        usage,
        provider: target.provider.clone(),
        model: target.model.clone(),
        tokens_per_sec,
        cost_usd: if cost > 0.0 { Some(cost) } else { None },
        background,
    })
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
            TurnEvent::TokenUsage(call) => {
                assert!(call.cost_usd.is_some());
                assert_eq!(call.tokens_per_sec, Some(50.0));
                assert!(!call.background);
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
            TurnEvent::TokenUsage(call) => assert!(call.cost_usd.is_none()),
            _ => panic!("expected TokenUsage"),
        }
    }

    #[test]
    fn usage_event_can_mark_background_requests() {
        let target = ModelTarget {
            provider: "custom".into(),
            ..model_target()
        };
        match usage_event(&target, TokenUsage::default(), None, true) {
            TurnEvent::TokenUsage(call) => {
                assert_eq!(call.provider, "custom");
                assert!(call.background);
                assert!(call.tokens_per_sec.is_none());
            }
            _ => panic!("expected TokenUsage"),
        }
    }
}
