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
    fn cost(&self, usage: &TokenUsage, write_override: Option<f64>) -> f64 {
        let long_rate = write_override.unwrap_or(2.0 * self.input);
        let input = usage.prompt_tokens.unwrap_or(0) as f64;
        let output = usage.completion_tokens.unwrap_or(0) as f64;
        let cache_read = usage.cache_read_tokens.unwrap_or(0) as f64;
        let writes = usage.cache_write_tokens.unwrap_or(0);
        let long = usage.cache_write_1h_tokens.unwrap_or(0).min(writes);
        (self.input * input
            + self.output * output
            + self.cache_read * cache_read
            + self.cache_write * f64::from(writes - long)
            + long_rate * f64::from(long))
            / 1_000_000.0
    }

    pub fn is_zero(&self) -> bool {
        self.input == 0.0 && self.output == 0.0 && self.cache_read == 0.0 && self.cache_write == 0.0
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

#[derive(Debug, Clone)]
pub struct ResolvedPricing {
    pub pricing: ModelPricing,
    pub source: PricingSource,
    tiers: Vec<(u32, ModelPricing)>,
    use_reported_cost: bool,
    write_override: Option<f64>,
}

impl ResolvedPricing {
    pub fn cost(&self, usage: &TokenUsage) -> Option<f64> {
        if self.use_reported_cost {
            if let Some(cost) = usage.reported_cost_usd {
                return Some(cost);
            }
        }
        if self.source == PricingSource::None || !usage.has_any() {
            return None;
        }
        let input = crate::sum_tokens([
            usage.prompt_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ])
        .unwrap_or(0);
        let rates = self
            .tiers
            .iter()
            .filter(|(threshold, _)| input > *threshold)
            .max_by_key(|(threshold, _)| threshold)
            .map_or(self.pricing, |(_, rates)| *rates);
        Some(rates.cost(usage, self.write_override))
    }
}

pub fn resolve(
    model: &str,
    provider_type: &str,
    api_base: &str,
    config: &ModelConfig,
) -> ResolvedPricing {
    let entry = crate::catalog::lookup(provider_type, api_base, model).unwrap_or_default();
    let rates = resolve_rates(config, entry.pricing);
    let prices = |r: Rates| ModelPricing {
        input: r.input.unwrap_or_default(),
        output: r.output.unwrap_or_default(),
        cache_read: r.cache_read.unwrap_or_default(),
        cache_write: r.cache_write.unwrap_or_default(),
    };
    ResolvedPricing {
        pricing: prices(rates),
        source: rates.source,
        tiers: entry
            .tiers
            .into_iter()
            .map(|(size, p)| (size, prices(resolve_rates(config, Some(p)))))
            .collect(),
        use_reported_cost: rates.source != PricingSource::Config
            && url::Url::parse(api_base).is_ok_and(|url| {
                url.host_str()
                    .is_some_and(|host| host == "openrouter.ai" || host.ends_with(".openrouter.ai"))
            }),
        write_override: config.cache_write_cost,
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
        cache_read: config
            .cache_read_cost
            .or(catalog.map(|p| p.cache_read))
            .or(config.input_cost),
        cache_write: config
            .cache_write_cost
            .or(catalog.map(|p| p.cache_write))
            .or(config.input_cost),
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
            ..Default::default()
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
            ..Default::default()
        };
        assert!((p.cost(&u, None) - 2.0).abs() < 1e-9);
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
        assert!((p.cost(&u, None) - expected).abs() < 1e-9);
    }

    #[test]
    fn pricing_applies_tiers_to_total_input_and_prices_mixed_cache_durations() {
        let config = ModelConfig {
            input_cost: Some(1.0),
            ..Default::default()
        };
        let mut resolved = resolve("test", "openai-compatible", "", &config);
        resolved.tiers = vec![(
            200_000,
            ModelPricing {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
            },
        )];
        let mut u = usage(0, 0, 100_000, 100_000, 0);
        assert_eq!(resolved.cost(&u), Some(0.2));
        u.prompt_tokens = Some(100_000);
        u.cache_write_1h_tokens = Some(40_000);
        assert_eq!(resolved.cost(&u), Some(0.795));
    }

    #[test]
    fn openrouter_reported_zero_beats_estimate_unless_prices_are_configured() {
        let mut config = ModelConfig::default();
        let price = |cfg: &ModelConfig| {
            resolve(
                "test",
                "openai-compatible",
                "https://openrouter.ai/api/v1",
                cfg,
            )
        };
        let mut u = usage(10, 0, 0, 0, 0);
        u.reported_cost_usd = Some(0.0);
        assert_eq!(price(&config).cost(&u), Some(0.0));
        let regional = resolve(
            "test",
            "openai-compatible",
            "https://eu.openrouter.ai",
            &config,
        );
        assert_eq!(regional.cost(&u), Some(0.0));
        config.input_cost = Some(1.0);
        assert_eq!(price(&config).cost(&u), Some(0.00001));
    }

    // ---- ModelPricing::is_zero ----

    #[test]
    fn is_zero_checks_cache_rates_too() {
        let p = ModelPricing {
            input: 0.0,
            output: 0.0,
            cache_read: 99.0,
            cache_write: 99.0,
        };
        assert!(!p.is_zero());
        assert!(ZERO.is_zero());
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
