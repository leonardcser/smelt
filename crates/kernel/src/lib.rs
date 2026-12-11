//! The model loop an agent runs on, as a library.
//!
//! [`run`] drives one turn: it sends the conversation to the model, runs the
//! tool calls the model makes through [`Tools`] once [`Policy`] allows them,
//! and repeats until the model answers. A [`Hooks`] implementation may shape
//! each request and response. The kernel never spawns a task and holds no
//! channel to a frontend: the caller awaits the turn, receives its events
//! through [`Services::events`], steers it with [`Control`]s, and cancels it
//! with [`Control::Cancel`] or by dropping the future.

mod agent;
mod ask;
mod compact;
mod control;
mod errors;
mod estimate;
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

pub use agent::Agent;
pub use ask::{ask, Ask};
pub use compact::{boundary, compact, summary_message, Compacted};
pub use control::{Control, Controls};
pub use estimate::serialized_json_len;
/// The future type the kernel's traits return.
pub use futures_util::future::BoxFuture;
pub use protocol::Compaction;
pub use result_dedup::dedup_tool_results;
pub use services::{
    AllowAll, CombinedTools, Events, Hooks, NoHooks, NoTools, OutputSink, Policy,
    PreparedRequestMessages, RequestAttempt, RequestDecision, RequestPurpose, Services, ToolCall,
    Tools, Verdict,
};
pub use settings::TurnSettings;
pub use stream::{normalize_reasoning_summary, ReasoningSummaryPhase};
pub use trim::ToolOutputBudget;
pub use turn::{run, Outcome, Turn};
