use crate::public_status::StatusReport;
use protocol::session::{SubmissionId, TurnSummary};
use protocol::{InvocationId, TokenUsage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Resources shared by `session get` and the `sessions/*` read methods.
pub const RESOURCES: &[&str] = &[
    "models",
    "providers",
    "usage",
    "modes",
    "commands",
    "permissions",
    "requests",
    "submissions",
    "turns",
    "messages",
];
pub const fn default_turn_limit() -> usize {
    32
}
pub const fn default_message_limit() -> usize {
    20
}

#[derive(Debug, Serialize, Deserialize)]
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
    pub fast_mode: bool,
    pub context: Context,
    pub cost_usd: f64,
    pub tokens: TokenUsage,
    pub ephemeral: bool,
    pub read_only: bool,
    pub unflushed: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Context {
    pub tokens: Option<u32>,
    pub window: Option<u32>,
    pub stale: bool,
    pub recalculating: bool,
}

#[derive(Debug, Serialize, Deserialize)]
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
#[derive(Debug, Serialize, Deserialize)]
pub struct Capabilities {
    pub input_modalities: Vec<String>,
    pub images: bool,
    pub reasoning: Option<bool>,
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
#[derive(Debug, Serialize, Deserialize)]
pub struct SubmissionInfo {
    pub submission: SubmissionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub state: String,
    pub turn: Option<u64>,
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
