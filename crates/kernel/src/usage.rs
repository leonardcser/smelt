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
    pub fn record(&self, mut attempt: RequestAttempt<'_>, hooks: &dyn Hooks, events: Events<'_>) {
        let background = matches!(attempt.purpose, RequestPurpose::Ask { .. });
        let report = match attempt.info.result {
            Ok(response) if background || response.usage.has_any() => {
                Some((&response.usage, response.tokens_per_sec))
            }
            Err(ProviderError::MalformedResponse { usage, .. }) if usage.has_any() => {
                Some((usage.as_ref(), None))
            }
            _ => None,
        };
        let mut totals = self.0.lock().unwrap();
        totals.attempts += 1;
        if let Some((usage, _)) = report {
            totals.usage.accumulate(usage);
        }
        drop(totals);
        if let Some((usage, speed)) = report {
            let call = price_request(attempt.model, usage.clone(), speed, background);
            attempt.cost_usd = call.cost_usd;
            events(TurnEvent::TokenUsage(call));
        }
        hooks.on_request_attempt(&attempt);
    }

    pub fn finish(self) -> Totals {
        self.0.into_inner().unwrap()
    }
}

fn price_request(
    target: &ModelTarget,
    usage: TokenUsage,
    tokens_per_sec: Option<f64>,
    background: bool,
) -> protocol::RequestUsage {
    let resolved = smelt_llm::resolve_pricing(
        &target.model,
        &target.provider_type,
        &target.api_base,
        &target.config,
    );
    let cost_usd = resolved.cost(&usage);
    protocol::RequestUsage {
        usage,
        provider: target.provider.clone(),
        model: target.model.clone(),
        tokens_per_sec,
        cost_usd,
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
            ..Default::default()
        };
        let call = price_request(&target, usage, Some(50.0), false);
        assert_eq!(call.cost_usd, Some(10.0));
        assert_eq!(call.tokens_per_sec, Some(50.0));
        assert!(!call.background);
    }

    #[test]
    fn usage_event_has_no_cost_when_pricing_is_zero() {
        let target = ModelTarget {
            provider_type: "openai-compatible".into(),
            provider: "openai-compatible".into(),
            config: ModelConfig::default(),
            ..model_target()
        };
        let call = price_request(&target, TokenUsage::default(), None, false);
        assert!(call.cost_usd.is_none());
    }

    #[test]
    fn usage_event_can_mark_background_requests() {
        let target = ModelTarget {
            provider: "custom".into(),
            ..model_target()
        };
        let call = price_request(&target, TokenUsage::default(), None, true);
        assert_eq!(call.provider, "custom");
        assert!(call.background);
        assert!(call.tokens_per_sec.is_none());
    }
}
