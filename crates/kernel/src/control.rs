//! Input a host sends a running turn.

use protocol::{AgentMode, HistoryAppend, ModelTarget, ReasoningEffort, StartTurnInput, SteerId};
use smelt_llm::Provider;
use tokio::sync::mpsc;

/// Input for a running turn. The turn applies each at the next point where
/// it is safe: steers join the conversation at a step boundary, and settings
/// apply to the next request.
pub enum Control {
    /// Stop the turn. Unfinished tool calls answer as cancelled.
    Cancel,
    /// Add input to the conversation. The turn reports it with `Steered`
    /// once it joins, or `Withdrawn` when withdrawn first.
    Steer {
        id: SteerId,
        input: StartTurnInput,
    },
    /// Take back steers that have not joined the conversation.
    Withdraw(Vec<SteerId>),
    /// Add a note or other item before the next request.
    Append(HistoryAppend),
    ReasoningEffort(ReasoningEffort),
    FastMode(bool),
    /// Switch modes. The next request offers the tools of the new mode.
    Mode(AgentMode),
    /// Continue on another model.
    Model(Box<ModelSwitch>),
    /// Replace the system prompt, as when the project context changed.
    SystemPrompt(String),
}

/// The model a turn continues on, with its system prompt.
pub struct ModelSwitch {
    pub provider: Provider,
    pub target: ModelTarget,
    pub system_prompt: String,
}

/// How a running turn receives its [`Control`]s.
pub type Controls = mpsc::UnboundedReceiver<Control>;
