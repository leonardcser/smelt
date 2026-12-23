//! A turn's result is independent of the history used to resume it.

use protocol::{Content, HistoryItem, ModelError, TokenUsage, TurnMeta};
use serde::Deserialize;
use serde_json::Value;
use std::{borrow::Cow, fmt, time::Duration};

/// Limits apply to one turn. By default all limits are disabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct Budget {
    pub max_rounds: Option<usize>,
    pub max_tool_calls: Option<usize>,
    pub timeout: Option<Duration>,
}

impl Budget {
    pub fn new() -> Self {
        Self::default()
    }

    /// Main model requests, excluding transport retries, context repair and summaries.
    pub fn max_rounds(mut self, count: usize) -> Self {
        self.max_rounds = Some(count);
        self
    }

    /// Reserve whole batches before dispatch. Rejected calls also count.
    pub fn max_tool_calls(mut self, count: usize) -> Self {
        self.max_tool_calls = Some(count);
        self
    }

    /// Wall time, including tools, hooks, retries and compaction.
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = Some(duration);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetKind {
    Rounds,
    ToolCalls,
    Timeout,
}

#[derive(Debug, Default)]
pub struct TurnStats {
    pub rounds: usize,
    /// Calls charged against the budget, including rejections.
    pub tool_calls: usize,
    /// Calls dispatched to a tool, even if cancelled or failed. A dispatch
    /// does not prove that an external side effect occurred.
    pub tools_started: usize,
    /// Calls rejected before dispatch (including malformed calls and policy denials).
    pub tools_rejected: usize,
    pub provider_attempts: usize,
    pub compactions: usize,
}

#[derive(Debug, PartialEq)]
pub enum Completion {
    Assistant(Content),
    Tool {
        name: String,
        result: Value,
    },
    /// A hook ended the turn without an answer.
    Finished,
}

/// Why a turn stopped without a successful completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnError {
    Interrupted,
    BudgetExhausted(BudgetKind),
    Failed(ModelError),
}

#[derive(Debug)]
pub struct Outcome {
    pub result: Result<Completion, TurnError>,
    /// The conversation after the turn, without the system prompt.
    pub history: Vec<HistoryItem>,
    pub meta: TurnMeta,
    pub stats: TurnStats,
    /// Total reported usage, including automatic summaries and failed attempts.
    pub usage: TokenUsage,
}

impl fmt::Display for TurnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::Interrupted => f.write_str("turn interrupted"),
            Self::BudgetExhausted(kind) => write!(f, "turn budget exhausted: {kind:?}"),
        }
    }
}

impl std::error::Error for TurnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// Reading a specific answer can fail even when the turn succeeded.
#[derive(Debug)]
pub enum OutcomeError {
    Turn(TurnError),
    Expected(&'static str),
    Decode(serde_json::Error),
}

impl fmt::Display for OutcomeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Turn(error) => error.fmt(f),
            Self::Expected(what) => write!(f, "expected {what}"),
            Self::Decode(error) => write!(f, "invalid terminal tool result: {error}"),
        }
    }
}

impl std::error::Error for OutcomeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Turn(error) => Some(error),
            Self::Decode(error) => Some(error),
            Self::Expected(_) => None,
        }
    }
}

impl Outcome {
    fn completion(&self) -> Result<&Completion, OutcomeError> {
        self.result
            .as_ref()
            .map_err(|error| OutcomeError::Turn(error.clone()))
    }

    pub fn final_content(&self) -> Result<&Content, OutcomeError> {
        match self.completion()? {
            Completion::Assistant(content) => Ok(content),
            _ => Err(OutcomeError::Expected("an assistant answer")),
        }
    }

    pub fn final_text(&self) -> Result<Cow<'_, str>, OutcomeError> {
        let text = self.final_content()?.text_content();
        if text.trim().is_empty() {
            return Err(OutcomeError::Expected("nonempty assistant text"));
        }
        Ok(text)
    }

    pub fn tool_result<'a, T: Deserialize<'a>>(&'a self) -> Result<T, OutcomeError> {
        match self.completion()? {
            Completion::Tool { result, .. } => T::deserialize(result).map_err(OutcomeError::Decode),
            _ => Err(OutcomeError::Expected("a terminal tool result")),
        }
    }
}
