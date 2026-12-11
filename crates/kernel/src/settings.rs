//! How a conversation talks to its model, shared by its turns and asks.

use crate::trim::ToolOutputBudget;
use protocol::{ModelTarget, ReasoningEffort};

/// How a conversation talks to its model. Every turn of a conversation uses
/// the same settings, and an ask that uses them too shares the turns' prompt
/// cache.
#[derive(Clone, Debug)]
pub struct TurnSettings {
    pub model: ModelTarget,
    pub system_prompt: String,
    pub reasoning_effort: ReasoningEffort,
    /// Asks the provider for its faster service tier, where it has one.
    pub fast_mode: bool,
    /// Asks the provider to keep its prompt cache longer, where it can.
    pub cache_ttl_long: bool,
    /// Keys the provider's prompt cache, so every request of a session
    /// shares it.
    pub session_id: String,
    /// How much of each tool result the model sees.
    pub tool_output: ToolOutputBudget,
}

impl TurnSettings {
    /// Talks to `model` with no system prompt and default settings. Set
    /// fields to change any of them.
    pub fn new(model: ModelTarget) -> Self {
        Self {
            model,
            system_prompt: String::new(),
            reasoning_effort: ReasoningEffort::default(),
            fast_mode: false,
            cache_ttl_long: false,
            session_id: String::new(),
            tool_output: ToolOutputBudget::default(),
        }
    }
}
