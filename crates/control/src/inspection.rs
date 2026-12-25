use crate::public_status::StatusReport;
use protocol::session::TurnSummary;
use protocol::{InvocationId, ReasoningEffort, TokenUsage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::sync::broadcast::{self, error::RecvError};

pub const fn default_turn_limit() -> usize {
    32
}
pub const fn default_message_limit() -> usize {
    20
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub pid: u32,
    #[serde(flatten)]
    pub report: StatusReport,
    pub model: Option<ModelInfo>,
    pub requested_model: Option<String>,
    pub availability: String,
    pub unavailable_reason: Option<String>,
    pub mode_pending: bool,
    pub reasoning: String,
    pub reasoning_pending: bool,
    /// The efforts that a user steps through, in order.
    #[serde(default)]
    pub reasoning_cycle: Vec<ReasoningEffort>,
    pub fast_mode: bool,
    pub context: Context,
    pub cost_usd: f64,
    pub tokens: TokenUsage,
    pub ephemeral: bool,
    pub read_only: bool,
    pub unflushed: bool,
    /// Roots of the projects added to the session.
    pub projects: Vec<String>,
}

/// An input that waits for the next model request or the next turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    /// `request` or `turn`.
    pub stage: String,
    pub text: String,
    pub sent_at_ms: Option<u64>,
}

/// What a session does now, as its status line tells it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Work {
    /// `idle`, `working`, `retrying`, `paused`, `busy`, `done` or
    /// `interrupted`.
    pub state: String,
    /// What it works on, such as `compacting`.
    pub label: String,
    /// How the last turn ended, `done` or `interrupted`, until another runs.
    pub outcome: Option<String>,
    /// How long the work takes so far, or took.
    pub elapsed_ms: u64,
    /// The time goes on.
    pub running: bool,
    pub retry: Option<Retry>,
    pub foreground: Option<Foreground>,
    pub tokens_per_second: Option<f64>,
}

/// A failed model request that waits for its next attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry {
    pub attempt: u32,
    pub remaining_ms: u64,
}

/// The running calls that wait for work they can leave in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Foreground {
    pub count: u32,
    /// How long the oldest has waited.
    pub waited_ms: u64,
}

impl Default for Work {
    /// Nothing runs, and nothing ran yet.
    fn default() -> Self {
        Self {
            state: "idle".into(),
            label: String::new(),
            outcome: None,
            elapsed_ms: 0,
            running: false,
            retry: None,
            foreground: None,
            tokens_per_second: None,
        }
    }
}

impl Work {
    /// The same work at any time of its progress.
    pub fn timeless(&self) -> Self {
        Self {
            elapsed_ms: if self.running { 0 } else { self.elapsed_ms },
            retry: self.retry.map(|retry| Retry {
                remaining_ms: 0,
                ..retry
            }),
            foreground: self.foreground.map(|foreground| Foreground {
                waited_ms: 0,
                ..foreground
            }),
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Context {
    pub tokens: Option<u32>,
    pub window: Option<u32>,
    pub stale: bool,
    pub recalculating: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelInfo {
    pub key: String,
    pub name: String,
    pub display_name: Option<String>,
    pub resolved: Option<String>,
    pub provider: String,
    pub provider_type: String,
    pub visible: bool,
    pub capabilities: Capabilities,
    pub pricing: Option<crate::Rates>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Capabilities {
    pub input_modalities: Vec<String>,
    pub images: bool,
    pub reasoning: Option<bool>,
    /// The efforts it is known to support.
    #[serde(default)]
    pub reasoning_efforts: Vec<ReasoningEffort>,
    #[serde(default)]
    pub default_reasoning_effort: Option<ReasoningEffort>,
    pub fast_mode: bool,
    pub tool_calling: bool,
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ModeInfo {
    pub name: String,
    pub label: String,
    pub access: protocol::Access,
    pub above: String,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Permissions {
    pub projects: BTreeMap<String, String>,
    pub roots: Vec<String>,
    pub directories: BTreeMap<String, String>,
    pub tools: BTreeMap<String, protocol::Access>,
    pub paths: BTreeMap<String, protocol::Access>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub name: String,
    pub provider_type: String,
    pub authenticated: Option<bool>,
    pub managed_usage: bool,
    pub plan: Option<String>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Usage {
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    pub accounts: BTreeMap<String, crate::CachedUsage>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveEvent {
    pub session: String,
    #[serde(flatten)]
    pub event: Event,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Started {
        turn: u64,
    },
    Text {
        turn: u64,
        text: String,
    },
    DraftAccepted {
        turn: u64,
    },
    DraftRejected {
        turn: u64,
    },
    ToolStarted {
        turn: u64,
        invocation: InvocationId,
        tool: String,
    },
    ToolFinished {
        turn: u64,
        invocation: InvocationId,
        rejected: bool,
    },
    Usage {
        turn: u64,
        tokens: TokenUsage,
        cost_usd: Option<f64>,
    },
    Ended(TurnSummary),
    Lagged {
        skipped: u64,
    },
}

/// An independent view of one opening of a conversation in this process. A
/// slow observer sees a gap, never backpressure on the owner.
pub struct Observer(broadcast::Receiver<Event>);

impl Observer {
    pub fn new(events: broadcast::Receiver<Event>) -> Self {
        Self(events)
    }

    pub async fn next(&mut self) -> Option<Event> {
        match self.0.recv().await {
            Ok(event) => Some(event),
            Err(RecvError::Lagged(skipped)) => Some(Event::Lagged { skipped }),
            Err(RecvError::Closed) => None,
        }
    }
}
