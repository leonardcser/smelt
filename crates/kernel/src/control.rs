//! Input a host sends a running turn.

use protocol::{HistoryAppend, ModelTarget, ReasoningEffort, StartTurnInput, SteerId};
use tokio::sync::mpsc;

/// Input for a running turn. The turn applies each at the next point where
/// it is safe: steers join the conversation at a step boundary, and settings
/// apply to the next request.
pub enum Control {
    /// Stop the turn. Unfinished tool calls answer as cancelled.
    Cancel,
    /// Add input to the conversation. The turn reports it with `Steered`
    /// once it joins, or `Withdrawn` when withdrawn first. Input already
    /// received at a terminal tool or budget boundary joins history without
    /// starting another request. The host retains unacknowledged input.
    Steer {
        id: SteerId,
        input: StartTurnInput,
    },
    /// Take back steers that have not joined the conversation.
    Withdraw(Vec<SteerId>),
    /// Add a note or other item before the next request. A turn that ends
    /// first leaves it unacknowledged, and the host retains it.
    Append(HistoryAppend),
    ReasoningEffort(ReasoningEffort),
    FastMode(bool),
    /// Continue on another model, with its system prompt.
    Model {
        target: Box<ModelTarget>,
        system_prompt: String,
    },
    /// Replace the system prompt, as when the project context changed.
    SystemPrompt(String),
}

/// How a running turn receives its [`Control`]s.
pub type Controls = mpsc::UnboundedReceiver<Control>;
