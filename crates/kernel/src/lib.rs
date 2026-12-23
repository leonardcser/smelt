//! The model loop an agent runs on, as a library.
//!
//! [`run`] drives one turn: it sends the conversation to the model, runs the
//! tool calls the model makes through [`Tools`] once [`Policy`] allows them,
//! and repeats until the model answers. A [`Hooks`] implementation may shape
//! each request and response. The kernel never spawns a task and holds no
//! channel to a frontend: the caller awaits the turn, receives its events
//! through [`Services::events`], steers it with [`Control`]s, and cancels it
//! with [`Control::Cancel`] or by dropping the future.

mod ask;
mod chain;
mod compact;
mod compaction;
mod control;
mod errors;
mod estimate;
mod outcome;
pub mod queue;
mod result_dedup;
mod services;
mod settings;
mod steer;
mod stream;
#[cfg(test)]
mod test_support;
mod trim;
mod turn;
mod usage;

pub use ask::{ask, text_answer, Ask};
pub use chain::{CombinedHooks, CombinedPolicies};
pub use compact::{message_boundary, summarize_messages, SUMMARY_TASK};
pub use compaction::{
    summarize_history, Compaction, CompactionContext, CompactionReason, Summary, Threshold,
};
pub use control::{Control, Controls};
pub use estimate::serialized_json_len;
/// The future type the kernel's traits return.
pub use futures_util::future::BoxFuture;
pub use outcome::{Budget, BudgetKind, Completion, Outcome, OutcomeError, TurnError, TurnStats};
pub use protocol::{CompactionPrompt, CompactionState};
pub use result_dedup::dedup_tool_results;
pub use services::{
    AllowAll, CombinedTools, Events, Hooks, NoHooks, NoTools, OutputSink, Policy,
    PreparedRequestMessages, RequestAttempt, RequestDecision, RequestPurpose, Services, ToolCall,
    ToolResult, Tools, TurnContext, Verdict,
};
pub use settings::TurnSettings;
pub use stream::{normalize_reasoning_summary, ReasoningSummaryPhase};
pub use trim::ToolOutputBudget;
pub use turn::{run, Turn};
