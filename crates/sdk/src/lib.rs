//! Build coding agents and agent harnesses on the foundations smelt runs on.
//!
//! An [`Agent`] holds a conversation with one model. Each [`Agent::send`]
//! runs a turn: it asks the model, runs the tool calls the model makes, and
//! asks again until the model answers. Everything a turn does arrives as a
//! [`TurnEvent`].
//!
//! ```no_run
//! # async fn demo() {
//! use smelt_sdk::{Agent, ModelTarget, TurnEvent};
//!
//! let model = ModelTarget::new(
//!     "anthropic",
//!     "https://api.anthropic.com/v1",
//!     std::env::var("ANTHROPIC_API_KEY").unwrap(),
//!     "claude-sonnet-5-5",
//! );
//! let mut agent = Agent::new(model)
//!     .system_prompt("You are a coding agent.")
//!     .tools(smelt_sdk::tools::Toolset::builtin("."));
//! agent
//!     .send("List the files here.", &|event| {
//!         if let TurnEvent::TextDelta { delta } = event {
//!             print!("{delta}");
//!         }
//!     })
//!     .await;
//! # }
//! ```
//!
//! [`model_from_env`] picks the model from the usual provider variables
//! instead.
//!
//! A harness shapes a turn through three traits:
//!
//! - [`Tools`] offers tools and runs their calls. [`tools::Toolset`] holds
//!   built-in tools and your own [`tools::Tool`]s, `mcp::tools::McpTools`
//!   those of MCP servers, and [`CombinedTools`] offers several sources as one.
//!   [`tools::Tool::describe`] tells the model about a tool in your own words.
//! - [`Policy`] decides whether a call may run, as by asking the user.
//! - [`Hooks`] edits requests and responses and sees every request attempt,
//!   as for logging.
//!
//! When a conversation outgrows its model's context window, [`compact`]
//! summarizes its older messages. [`Agent::compaction`] does it on its own
//! when a turn hits the limit, and [`Agent::compact`] on demand.
//!
//! [`TurnSettings`] say how a conversation talks to its model. To steer or
//! cancel a turn while it runs, use [`run`] with a [`Turn`] instead of an
//! [`Agent`]. For one request outside the conversation, such as a title,
//! use [`ask`] with an [`Ask`].
//!
//! The layers underneath stay available: [`llm`] talks to model providers,
//! [`kernel`] runs turns, and [`protocol`] holds the types they share.

mod env_model;

pub use env_model::{model_from_env, EnvModelError, DEFAULT_ANTHROPIC_MODEL};
pub use protocol;
pub use smelt_kernel as kernel;
pub use smelt_llm as llm;
#[cfg(feature = "mcp")]
pub use smelt_mcp as mcp;
#[cfg(feature = "tools")]
pub use smelt_tools as tools;

pub use protocol::{
    Compaction, Content, HistoryItem, Message, ModelError, ModelErrorKind, ModelTarget,
    ReasoningEffort, StartTurnInput, TokenUsage, ToolOutcome, TurnEvent,
};
pub use smelt_kernel::{
    ask, compact, run, Agent, AllowAll, Ask, BoxFuture, CombinedTools, Compacted, Control,
    Controls, Hooks, NoHooks, NoTools, Outcome, OutputSink, Policy, Services, ToolCall,
    ToolOutputBudget, Tools, Turn, TurnSettings, Verdict,
};
