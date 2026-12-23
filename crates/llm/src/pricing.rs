//! Cost resolution: layers a user override on top of the models.dev
//! catalog. Catalog fetch + storage lives in [`crate::catalog`].

use crate::ModelConfig;
use protocol::TokenUsage;

/// Per-model pricing in USD per 1M tokens.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl ModelPricing {
    pub fn cost(&self, usage: &TokenUsage) -> f64 {
        let input = usage.prompt_tokens.unwrap_or(0) as f64;
        let output = usage.completion_tokens.unwrap_or(0) as f64;
        let cache_read = usage.cache_read_tokens.unwrap_or(0) as f64;
        let cache_write = usage.cache_write_tokens.unwrap_or(0) as f64;
        (self.input * input
            + self.output * output
            + self.cache_read * cache_read
            + self.cache_write * cache_write)
            / 1_000_000.0
    }

    pub fn is_zero(&self) -> bool {
        self.input == 0.0 && self.output == 0.0
    }
}

#[cfg(test)]
const ZERO: ModelPricing = ModelPricing {
    input: 0.0,
    output: 0.0,
    cache_read: 0.0,
    cache_write: 0.0,
};

pub use protocol::managed_usage::{PricingSource, Rates};

#[derive(Debug, Clone, Copy)]
pub struct ResolvedPricing {
    pub pricing: ModelPricing,
    pub source: PricingSource,
}

pub fn resolve(
    model: &str,
    provider_type: &str,
    api_base: &str,
    config: &ModelConfig,
) -> ResolvedPricing {
    let catalog = crate::catalog::lookup(provider_type, api_base, model).and_then(|e| e.pricing);
    let rates = resolve_rates(config, catalog);
    ResolvedPricing {
        source: rates.source,
        pricing: ModelPricing {
            input: rates.input.unwrap_or_default(),
            output: rates.output.unwrap_or_default(),
            cache_read: rates.cache_read.unwrap_or_default(),
            cache_write: rates.cache_write.unwrap_or_default(),
        },
    }
}

pub fn resolve_rates(config: &ModelConfig, catalog: Option<ModelPricing>) -> Rates {
    let source = if config.input_cost.is_some()
        || config.output_cost.is_some()
        || config.cache_read_cost.is_some()
        || config.cache_write_cost.is_some()
    {
        PricingSource::Config
    } else if catalog.is_some() {
        PricingSource::Catalog
    } else {
        PricingSource::None
    };
    Rates {
        source,
        input: config.input_cost.or(catalog.map(|p| p.input)),
        output: config.output_cost.or(catalog.map(|p| p.output)),
        cache_read: config.cache_read_cost.or(catalog.map(|p| p.cache_read)),
        cache_write: config.cache_write_cost.or(catalog.map(|p| p.cache_write)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::TokenUsage;

    #[test]
    fn inspection_distinguishes_a_free_rate_from_a_missing_one() {
        let config = ModelConfig {
            input_cost: Some(0.0),
            ..ModelConfig::default()
        };
        let rates = resolve_rates(&config, None);
        assert_eq!(rates.input, Some(0.0));
        assert_eq!(rates.output, None);
        assert_eq!(resolve_rates(&config, Some(ZERO)).output, Some(0.0));
    }

    fn usage(
        prompt: u32,
        completion: u32,
        cache_read: u32,
        cache_write: u32,
        reasoning: u32,
    ) -> TokenUsage {
        TokenUsage {
            context_tokens: None,
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            cache_read_tokens: Some(cache_read),
            cache_write_tokens: Some(cache_write),
            reasoning_tokens: Some(reasoning),
        }
    }

    // ---- ModelPricing::cost ----

    #[test]
    fn cost_treats_reasoning_as_output_detail() {
        let p = ModelPricing {
            input: 0.0,
            output: 2.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let u = TokenUsage {
            context_tokens: None,
            prompt_tokens: None,
            completion_tokens: Some(1_000_000),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: Some(250_000),
        };
        assert!((p.cost(&u) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn cost_combines_all_dimensions() {
        let p = ModelPricing {
            input: 3.0,
            output: 6.0,
            cache_read: 0.3,
            cache_write: 3.75,
        };
        let u = usage(1_000_000, 500_000, 200_000, 100_000, 50_000);
        let expected = 3.0 + 6.0 * 0.5 + 0.3 * 0.2 + 3.75 * 0.1;
        assert!((p.cost(&u) - expected).abs() < 1e-9);
    }

    // ---- ModelPricing::is_zero ----

    #[test]
    fn is_zero_depends_only_on_input_and_output() {
        let p = ModelPricing {
            input: 0.0,
            output: 0.0,
            cache_read: 99.0,
            cache_write: 99.0,
        };
        assert!(p.is_zero());
        let p = ModelPricing {
            input: 1.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        assert!(!p.is_zero());
        let p = ModelPricing {
            input: 0.0,
            output: 1.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        assert!(!p.is_zero());
    }

    // ---- resolve (catalog populated in OnceLock isn't accessible in tests, so cover via config override + None path) ----

    #[test]
    fn resolve_returns_none_source_when_no_config_override_and_catalog_empty() {
        let cfg = ModelConfig::default();
        let r = resolve("any-model", "openai-compatible", "", &cfg);
        assert_eq!(r.source, PricingSource::None);
        assert_eq!(r.pricing.input, 0.0);
    }

    #[test]
    fn resolve_uses_config_override_when_provided() {
        let cfg = ModelConfig {
            input_cost: Some(5.0),
            output_cost: Some(10.0),
            cache_read_cost: Some(0.5),
            cache_write_cost: Some(2.0),
            ..Default::default()
        };
        let r = resolve("m", "openai", "", &cfg);
        assert_eq!(r.source, PricingSource::Config);
        assert_eq!(r.pricing.input, 5.0);
        assert_eq!(r.pricing.output, 10.0);
        assert_eq!(r.pricing.cache_read, 0.5);
        assert_eq!(r.pricing.cache_write, 2.0);
    }

    #[test]
    fn resolve_config_override_partial_falls_back_to_zero_for_missing_fields_when_no_catalog() {
        let cfg = ModelConfig {
            input_cost: Some(5.0),
            ..Default::default()
        };
        let r = resolve("m", "openai-compatible", "", &cfg);
        assert_eq!(r.source, PricingSource::Config);
        assert_eq!(r.pricing.input, 5.0);
        assert_eq!(r.pricing.output, 0.0);
    }
}
