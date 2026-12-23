//! Model requests and tool-using agents with application-owned history.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use smelt_sdk::{Budget, Client, model_from_env};
//! let model = model_from_env(None)?;
//! let client = Client::new();
//! let title = client.ask(&model, "Name a star").text().await?;
//! let agent = client.agent(&model).session_id("stars").budget(Budget::new().max_rounds(4));
//! let outcome = agent.turn(title).run().await;
//! println!("{}", outcome.final_text()?);
//! let next = agent.turn("How far away?").history(outcome.history).run().await;
//! # Ok(()) }
//! ```
//!
//! An [`Agent`] holds settings and an application holds history, a plain
//! `Vec<HistoryItem>`. Three operations take both:
//!
//! - [`Agent::turn`] runs tools until the model answers. It takes the history
//!   and returns it with the turn, even after a failure.
//! - [`Agent::ask`] answers a side question.
//! - [`Agent::summarize`] makes a [`Summary`] to [`apply`](Summary::apply) now
//!   or after more turns:
//!
//! ```no_run
//! # async fn demo(agent: smelt_sdk::Agent, mut history: Vec<smelt_sdk::HistoryItem>) -> Result<(), Box<dyn std::error::Error>> {
//! let (summarizer, snapshot) = (agent.clone(), history.clone());
//! let summary = tokio::spawn(async move { summarizer.summarize(&snapshot).await });
//! history = agent.turn("Name a star").history(history).run().await.history;
//! if let Some(summary) = summary.await?? {
//!     summary.apply(&mut history);
//! }
//! # Ok(()) }
//! ```
//!
//! [`TurnRequest::controlled`] gives the host a [`TurnHandle`] to steer and
//! cancel one turn. Change a setting for one turn on a clone of the agent.
//!
//! [`Agent::tools`], [`Agent::hooks`],
//! [`Agent::policy`] and [`Agent::on_event`] add sources in registration order.
//! Schema-derived tools (`typed-tools`) are available by default. Enable
//! `tools` for built-ins or `mcp` for MCP sources. Nothing is registered implicitly.
//!
//! Use [`kernel`] for direct control of requests and turns, [`llm`] for
//! providers and [`protocol`] for shared data types.

mod agent;
mod client;
mod env_model;
#[cfg(feature = "typed-tools")]
mod tool;
mod turn;
pub use agent::Agent;
pub use client::{Client, EventContext, Inference};
#[cfg(feature = "typed-tools")]
pub use tool::{Tool, ToolSchemaError};
pub use turn::{TurnHandle, TurnRequest};

pub use env_model::{model_from_env, EnvModelError, DEFAULT_ANTHROPIC_MODEL};
pub use protocol;
pub use smelt_kernel as kernel;
pub use smelt_llm as llm;
#[cfg(feature = "mcp")]
pub use smelt_mcp as mcp;
#[cfg(feature = "tools")]
pub use smelt_tools as tools;

pub use protocol::{
    Content, HistoryItem, Message, ModelError, ModelErrorKind, ModelTarget, ReasoningEffort,
    StartTurnInput, SteerId, TokenUsage, ToolExecutionMode, ToolOutcome, TurnEvent,
};
pub use smelt_kernel::{
    BoxFuture, Budget, BudgetKind, CombinedHooks, CombinedPolicies, CombinedTools, Compaction,
    CompactionContext, CompactionPrompt, CompactionReason, CompactionState, Completion, Control,
    Hooks, Outcome, OutcomeError, Policy, PreparedRequestMessages, RequestAttempt, RequestDecision,
    Summary, Threshold, ToolCall, ToolOutputBudget, ToolResult, Tools, TurnContext, TurnError,
    TurnStats, Verdict,
};
pub use smelt_llm::{CancellationToken, FunctionSchema, ToolDefinition};
