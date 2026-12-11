//! smelt's own model loop, as a library.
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
mod control;
mod errors;
mod prompt;
mod request_log;
mod result_dedup;
mod services;
mod steer;
mod stream;
#[cfg(test)]
mod test_support;
mod trim;
mod turn;
mod usage;

pub use agent::Agent;
pub use ask::{ask, Ask};
pub use control::{Control, Controls};
/// The future type the kernel's traits return.
pub use futures_util::future::BoxFuture;
pub use prompt::{
    assemble_system_prompt, build_system_prompt, SystemPromptBehavior, SystemPromptCapabilities,
    HOST_INSTRUCTIONS,
};
pub use request_log::serialized_json_len;
pub use result_dedup::dedup_tool_results;
pub use services::{
    AllowAll, CombinedTools, Events, Hooks, NoHooks, NoTools, OutputSink, Policy,
    PreparedRequestMessages, RequestDecision, Services, ToolCall, Tools, Verdict,
};
pub use stream::{normalize_reasoning_summary, ReasoningSummaryPhase};
pub use turn::{run, Outcome, Turn};
