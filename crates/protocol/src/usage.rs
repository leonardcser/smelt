//! Token usage, turn metadata, and per-turn overrides.

use serde::{Deserialize, Serialize};

/// One model call, priced and attributed to the request that produced it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestUsage {
    pub usage: TokenUsage,
    /// Configured provider, not the transport or active pane.
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    pub tokens_per_sec: Option<f64>,
    pub cost_usd: Option<f64>,
    /// Background calls count toward cost but not conversation context.
    #[serde(default)]
    pub background: bool,
}

/// What many model calls used together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotal {
    pub calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    /// Unknown when no call has a price.
    pub cost_usd: Option<f64>,
}

impl std::ops::AddAssign for UsageTotal {
    fn add_assign(&mut self, other: Self) {
        self.calls += other.calls;
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        let costs = [self.cost_usd, other.cost_usd];
        self.cost_usd = costs.into_iter().flatten().reduce(|a, b| a + b);
    }
}

/// Which calls to models to add up, and what to tell apart. By default, all of
/// them make one total.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageQuery {
    /// In milliseconds since the Unix epoch.
    pub since_ms: Option<u64>,
    /// Only the calls before this.
    pub until_ms: Option<u64>,
    pub by: Vec<UsageBy>,
}

/// What a [`UsageQuery`] tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageBy {
    /// In UTC. Longer times are sums of days.
    Day,
    Provider,
    Model,
    Project,
    Session,
}

/// Parsed token usage from an API response.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Active model context size reported or derived for this response.
    ///
    /// Unlike `prompt_tokens`, this includes cached input and generated
    /// output when the provider reports them, because cached tokens and prior
    /// assistant output still occupy the next request's context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    /// Non-cached input tokens billed at the normal input rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u32>,
    /// Output tokens billed at the output rate. For providers that report
    /// reasoning tokens as an output detail, this already includes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u32>,
    /// Cached input tokens read from provider cache and billed at the cache-read rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u32>,
    /// Input tokens written into provider cache and billed at the cache-write rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u32>,
    /// Subset of cache writes with Anthropic's one-hour TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u32>,
    /// Per-request charge reported by the endpoint, before pricing overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
    /// Reasoning output tokens when the provider exposes them. This is a detail
    /// of `completion_tokens`, not an additive billing bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

impl TokenUsage {
    pub fn has_any(&self) -> bool {
        self.reported_cost_usd.is_some()
            || self.context_tokens.is_some()
            || self.prompt_tokens.is_some()
            || self.completion_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.reasoning_tokens.is_some()
    }

    /// Add another usage report into this accumulator.
    pub fn accumulate(&mut self, other: &TokenUsage) {
        fn add(a: &mut Option<u32>, b: Option<u32>) {
            if let Some(v) = b {
                *a = Some(a.unwrap_or(0).saturating_add(v));
            }
        }
        add(&mut self.prompt_tokens, other.prompt_tokens);
        add(&mut self.completion_tokens, other.completion_tokens);
        add(&mut self.cache_read_tokens, other.cache_read_tokens);
        add(&mut self.cache_write_tokens, other.cache_write_tokens);
        add(&mut self.cache_write_1h_tokens, other.cache_write_1h_tokens);
        add(&mut self.reasoning_tokens, other.reasoning_tokens);
        // `context_tokens` is a per-response active-window measurement, not a
        // cumulative usage counter. Session totals intentionally leave it unset.
    }
}

/// Per-turn metadata emitted by the engine at turn completion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnMeta {
    pub elapsed_ms: u64,
    /// Average end-to-end provider request throughput reported by this turn.
    /// This is completion tokens divided by full provider request elapsed time,
    /// including provider/network latency and excluding later tool execution.
    pub avg_tps: Option<f64>,
    /// Token speed displayed at this history point. This may carry the last
    /// observed speed forward when a turn completes without its own sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_tps: Option<f64>,
    pub interrupted: bool,
}

/// Per-level token budgets for budget-based thinking.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThinkingBudgets {
    pub low: u32,
    pub medium: u32,
    pub high: u32,
    pub max: u32,
}

impl ThinkingBudgets {
    /// Budget for a specific reasoning effort level.
    ///
    /// Extended and provider-defined labels have no numeric equivalent, so
    /// budget-based providers receive the configured maximum budget.
    pub fn for_effort(&self, effort: crate::ReasoningEffort) -> u32 {
        match effort {
            crate::ReasoningEffort::Off => 0,
            crate::ReasoningEffort::Low => self.low,
            crate::ReasoningEffort::Medium => self.medium,
            crate::ReasoningEffort::High => self.high,
            crate::ReasoningEffort::XHigh
            | crate::ReasoningEffort::Max
            | crate::ReasoningEffort::Ultra
            | crate::ReasoningEffort::Custom(_) => self.max,
        }
    }
}

/// Model-parameter overrides applied to a single turn.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelConfigOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<ThinkingBudgets>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- TokenUsage::accumulate ----

    #[test]
    fn accumulate_threads_all_five_fields() {
        let mut acc = TokenUsage {
            context_tokens: Some(99),
            prompt_tokens: Some(1),
            completion_tokens: Some(2),
            cache_read_tokens: Some(3),
            cache_write_tokens: Some(4),
            reasoning_tokens: Some(5),
            ..Default::default()
        };
        acc.accumulate(&TokenUsage {
            context_tokens: Some(199),
            prompt_tokens: Some(10),
            completion_tokens: Some(20),
            cache_read_tokens: Some(30),
            cache_write_tokens: Some(40),
            reasoning_tokens: Some(50),
            ..Default::default()
        });
        assert_eq!(acc.prompt_tokens, Some(11));
        assert_eq!(acc.completion_tokens, Some(22));
        assert_eq!(acc.cache_read_tokens, Some(33));
        assert_eq!(acc.cache_write_tokens, Some(44));
        assert_eq!(acc.reasoning_tokens, Some(55));
        assert_eq!(acc.context_tokens, Some(99));

        let mut empty = TokenUsage::default();
        empty.accumulate(&acc);
        assert_eq!(empty.prompt_tokens, Some(11));
        assert!(empty.context_tokens.is_none());
    }

    // ---- TokenUsage serde ----

    #[test]
    fn token_usage_omits_none_fields_on_serialize() {
        let u = TokenUsage {
            context_tokens: Some(8),
            prompt_tokens: Some(5),
            ..Default::default()
        };
        let v = serde_json::to_value(u).unwrap();
        assert_eq!(v, json!({"context_tokens": 8, "prompt_tokens": 5}));
    }

    // ---- ThinkingBudgets ----

    #[test]
    fn extended_and_custom_reasoning_efforts_use_the_maximum_numeric_budget() {
        let budgets = ThinkingBudgets {
            low: 1,
            medium: 2,
            high: 3,
            max: 4,
        };

        for effort in [
            crate::ReasoningEffort::XHigh,
            crate::ReasoningEffort::Max,
            crate::ReasoningEffort::Ultra,
            crate::ReasoningEffort::Custom("persistent".into()),
        ] {
            assert_eq!(budgets.for_effort(effort), 4);
        }
    }

    // ---- ModelConfigOverrides ----

    #[test]
    fn model_config_overrides_skips_none_fields() {
        let o = ModelConfigOverrides {
            temperature: Some(0.5),
            ..Default::default()
        };
        let v = serde_json::to_value(o).unwrap();
        assert_eq!(v, json!({"temperature": 0.5}));
    }
}
