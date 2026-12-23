//! Model requests and tool-using agents with application-owned history.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use smelt_sdk::{Budget, Client, model_from_env};
//! let model = model_from_env(None)?;
//! let client = Client::new();
//! let title = client.ask(&model, "Name a star").max_tokens(8).text().await?;
//! let agent = client.agent(&model).budget(Budget::new().max_rounds(4));
//! let outcome = agent.turn(title).session_id("stars").run().await;
//! println!("{}", outcome.final_text()?);
//! let next = agent.turn("How far away?").history(outcome.history).run().await;
//! # Ok(()) }
//! ```
//!
//! [`Agent::turn`] consumes and returns owned history. [`Agent::conversation`]
//! retains it for sequential use. [`TurnRequest::controlled`] gives the host a
//! [`TurnHandle`] alongside the turn future. For multiple callers, [`Agent::session`]
//! returns a cloneable queue handle and a driver you run yourself:
//!
//! ```no_run
//! # async fn demo(agent: smelt_sdk::Agent) -> Result<(), Box<dyn std::error::Error>> {
//! let (session, driver) = agent.session();
//! let task = tokio::spawn(driver);
//! let receipt = session.submit("Name a star").await?;
//! println!("{}", receipt.wait().await?.final_text()?);
//! let aside = session.ask("Which constellation is it in?").await?;
//! drop(session); // Let the driver drain and exit.
//! task.await?;
//! # Ok(()) }
//! ```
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
mod session;
#[cfg(feature = "typed-tools")]
mod tool;
pub use agent::{Agent, Conversation, ConversationState, TurnRequest};
pub use client::{Client, EventContext, Inference};
pub use session::{Receipt, Session, SubmissionState, TurnHandle, WaitError};
#[cfg(feature = "typed-tools")]
pub use tool::{Tool, ToolSchemaError};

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
    queue, BoxFuture, Budget, BudgetKind, CombinedHooks, CombinedPolicies, CombinedTools,
    Compaction, CompactionContext, CompactionPrompt, CompactionReason, Completion, Control, Hooks,
    Outcome, OutcomeError, Policy, PreparedRequestMessages, RequestAttempt, RequestDecision,
    Threshold, ToolCall, ToolOutputBudget, ToolResult, Tools, TurnContext, TurnError, TurnStats,
    Verdict,
};
pub use smelt_llm::{CancellationToken, FunctionSchema, ToolDefinition};
