//! Wire protocol between the engine and the UI.

use crate::content::Content;
use crate::message::{Message, ToolOutcome};
use crate::mode::{AgentMode, ReasoningEffort};
use crate::model::{ModelTarget, RequestRuntimeConfig};
use crate::style::StyledLines;
use crate::usage::{RequestUsage, TurnMeta};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Structured JSON output specification mirroring `engine::ResponseFormat`.
/// Lives on the wire so the TUI can forward Lua-provided schemas to the
/// engine without engine depending on the Lua surface.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResponseFormat {
    pub name: String,
    pub schema: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPrompt {
    #[default]
    Default,
    Append(String),
    /// The entire task message, without the default task or intent anchors.
    Replace(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Threshold {
    Tokens(u32),
    /// Inactive with an unknown context window.
    ContextPercent(u8),
}

/// How to summarize older exchanges. Explicit requests ignore automatic triggers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compaction {
    pub threshold: Option<Threshold>,
    pub recover_on_context_limit: bool,
    /// On EngineAsk, run as the session's speculative summary. CancelSummary
    /// or a newer summary ends it, but cancelling just the turn does not.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ahead: bool,
    /// Exchanges to retain verbatim, counting each assistant step and its
    /// tool results together.
    pub keep_recent: usize,
    pub prompt: CompactionPrompt,
    /// Model-facing introduction to a checkpoint. May be empty.
    pub prefix: String,
}

impl Default for Compaction {
    fn default() -> Self {
        Self {
            threshold: None,
            recover_on_context_limit: true,
            ahead: false,
            keep_recent: 1,
            prompt: CompactionPrompt::Default,
            prefix: crate::COMPACTION_SUMMARY_PREFIX.trim_end().into(),
        }
    }
}

impl Compaction {
    pub fn should_compact(&self, estimate: u32, context_window: Option<u32>) -> bool {
        match self.threshold {
            None => false,
            Some(Threshold::Tokens(limit)) => estimate >= limit,
            Some(Threshold::ContextPercent(p)) => context_window.is_some_and(|limit| {
                limit > 0 && u64::from(estimate) * 100 >= u64::from(limit) * u64::from(p)
            }),
        }
    }
}

/// What an auxiliary request accepts as its answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskReply {
    /// Whatever the model replies, tool calls included.
    #[default]
    Any,
    /// Text: tool calls are denied and the request is retried, as is an empty
    /// answer.
    Text,
    /// A summary of the older messages. Nothing old enough answers with
    /// neither a message nor an error.
    Summary(Compaction),
}

/// The live session history an auxiliary request continues. Agent backends
/// that keep their own copy of the conversation continue that copy instead of
/// receiving the history again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InheritedHistory {
    pub identity: crate::HistoryIdentity,
    pub items: Vec<crate::history::HistoryItem>,
    /// Directory for this session's files, where agent backends link their
    /// native sessions.
    pub artifact_dir: PathBuf,
}

impl InheritedHistory {
    /// The whole request for a backend that takes the conversation as
    /// messages: the history, then the request's own `messages`.
    pub fn messages(&self, messages: Vec<Message>) -> Vec<Message> {
        let mut out = crate::history::history_to_messages(&self.items);
        out.extend(messages);
        out
    }
}

/// Why a model request failed, for a turn or an ask. Lua sees it as the
/// `kind` field of an error, so plugins branch on it instead of parsing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorKind {
    Network,
    RateLimited,
    Quota,
    InvalidResponse,
    /// The model finished with neither text nor tool calls.
    EmptyAnswer,
    ContextWindow,
    CyberPolicy,
    Cancelled,
    Other,
}

impl ModelErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelErrorKind::Network => "network",
            ModelErrorKind::RateLimited => "rate_limited",
            ModelErrorKind::Quota => "quota",
            ModelErrorKind::InvalidResponse => "invalid_response",
            ModelErrorKind::EmptyAnswer => "empty_answer",
            ModelErrorKind::ContextWindow => "context_window",
            ModelErrorKind::CyberPolicy => "cyber_policy",
            ModelErrorKind::Cancelled => "cancelled",
            ModelErrorKind::Other => "other",
        }
    }
}

/// Where a native agent's own context compaction stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeCompaction {
    Started,
    Finished {
        /// Context size before and after, when the agent reports them.
        before_tokens: Option<u32>,
        after_tokens: Option<u32>,
    },
    Failed {
        message: Option<String>,
    },
    /// It stopped with no result, such as when interrupted.
    Stopped,
}

/// A failed model request: its kind and a one-line description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelError {
    pub kind: ModelErrorKind,
    /// Human-readable single-line description (newlines collapsed to spaces).
    pub message: String,
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {}

impl ModelError {
    /// The model gave no answer, stopping for `stop_reason` when it said why.
    pub fn empty_answer(stop_reason: Option<&str>) -> Self {
        Self {
            kind: ModelErrorKind::EmptyAnswer,
            message: match stop_reason {
                Some(reason) => format!("The model returned no answer (stop reason: {reason})"),
                None => "The model returned no answer".into(),
            },
        }
    }
}

/// How an allowed tool call runs alongside the turn's other calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    /// Starts as soon as it is allowed, alongside the other calls.
    #[default]
    Concurrent,
    /// Runs alone, after the concurrent calls, in the order it was allowed.
    /// For tools that wait on a person, such as `ask_user_question`.
    Sequential,
}

/// Process-unique identity for one model-initiated tool invocation.
///
/// Provider call IDs are semantic data and are not required to be unique. This
/// identity is allocated by the engine and routes the invocation's live events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InvocationId(u64);

impl InvocationId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// A new identity, unique in this process.
    pub fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Identity of one user action the host asks the engine to apply, such as
/// stopping a process. The host shows the action's effect at once; the engine
/// answers only when the action fails, with `ActionFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionId(u64);

impl ActionId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Session-unique identity for one message the host steered into a turn.
///
/// The engine answers each steer once: `Steered` when it joins the
/// conversation, or `Withdrawn` when the host takes it back first. Steers a
/// turn ends without either answer were never committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SteerId(u64);

impl SteerId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolVisibility {
    #[default]
    Interactive,
    Headless,
}

impl ToolVisibility {
    pub fn includes(self, headless_enabled: bool) -> bool {
        self == Self::Interactive || headless_enabled
    }
}

/// Explicit visibility and native-tool replacement for the Claude Code backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeCodeToolPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub replaces: Vec<String>,
}

/// A tool defined in Lua. Sent from TUI to engine so the engine
/// can include it in LLM tool definitions and proxy execution back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// When set, the tool is only available in these modes.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub modes: Option<Vec<AgentMode>>,
    #[serde(default)]
    pub execution_mode: ToolExecutionMode,
    /// When `true`, this tool replaces the core Rust tool of the
    /// same name. The engine drops the core definition from the LLM
    /// schema and dispatches calls to Lua instead. When `false`
    /// (default), registering a name that collides with a core tool
    /// is an error reported back to the user.
    #[serde(default)]
    pub override_core: bool,
    /// If false, the tool should be hidden from the model in headless mode.
    /// Defaults to true so existing tools remain visible.
    #[serde(default = "default_true")]
    pub headless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code: Option<ClaudeCodeToolPolicy>,
}

fn default_true() -> bool {
    true
}

/// Permission decision for a single tool call, produced by central policy
/// evaluation after tool metadata has been collected.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    #[default]
    Allow,
    Ask,
    Deny,
    #[serde(rename = "error")]
    Error(String),
}

/// A tool an agent runs itself rather than smelt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTool {
    /// The agent's provider type, such as `"claude-code"` or `"acp"`.
    pub origin: String,
    /// The agent's own name for the tool, such as Claude Code's `Bash`.
    pub name: String,
}

/// What a tool call may change, from least to most.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Reads files only.
    Read,
    /// Writes files inside the workspace, or runs in the write sandbox.
    Write,
    /// Writes outside the workspace, or runs without a sandbox. A call whose
    /// access is unknown counts as full.
    #[default]
    Full,
}

impl Access {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Full => "full",
        }
    }
}

/// Tool metadata evaluated for a specific invocation. These values
/// describe the call for display and auto-approval matching; they do not
/// grant permission to execute the tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolMetadata {
    /// Preflight validation error reported by the tool before execution.
    /// The central evaluator converts this into `Decision::Error`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub preflight_error: Option<String>,
    /// Styled one-line-or-more summary of this invocation. Comes from
    /// the tool's `summary(args)` Lua callback. Sole source of truth
    /// for the transcript header AND confirm dialog body header - the
    /// engine never extracts arg fields by tool name.
    #[serde(default)]
    pub summary: StyledLines,
    /// The access the permission policy resolved for this call.
    #[serde(default)]
    pub access: Access,
}

/// Complete tool evaluation result: tool-provided metadata plus the central
/// permission decision derived from that metadata, mode, origin, and policy.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolEvaluation {
    #[serde(default)]
    pub decision: Decision,
    #[serde(default)]
    pub metadata: ToolMetadata,
}

impl ToolEvaluation {
    pub fn deny() -> Self {
        Self {
            decision: Decision::Deny,
            metadata: ToolMetadata::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningKind {
    Summary,
    #[default]
    Raw,
}

/// Where the history a turn sees sits in its session's full history. The
/// first `model_prefix_len` items the turn sees, such as a compaction
/// summary, stand in for the session's items before `canonical_start`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelHistoryCoordinates {
    model_prefix_len: usize,
    canonical_start: usize,
}

impl ModelHistoryCoordinates {
    /// The turn sees the session's history as it is.
    pub const fn canonical() -> Self {
        Self {
            model_prefix_len: 0,
            canonical_start: 0,
        }
    }

    pub const fn projected(model_prefix_len: usize, canonical_start: usize) -> Self {
        Self {
            model_prefix_len,
            canonical_start,
        }
    }

    pub const fn model_prefix_len(self) -> usize {
        self.model_prefix_len
    }

    pub const fn canonical_start(self) -> usize {
        self.canonical_start
    }

    /// The session index of item `model_index` of the turn's history.
    pub fn canonical_index(self, model_index: usize) -> usize {
        self.canonical_start
            .saturating_add(model_index.saturating_sub(self.model_prefix_len))
    }

    /// `delta`, indexed in the turn's history, indexed in the session's
    /// instead. Items standing in for earlier history are dropped.
    pub fn canonical_delta(self, delta: HistoryDelta) -> HistoryDelta {
        let skip = self
            .model_prefix_len
            .saturating_sub(delta.first_index)
            .min(delta.items.len());
        HistoryDelta {
            first_index: self.canonical_index(delta.first_index + skip),
            items: delta.items.into_iter().skip(skip).collect(),
        }
    }
}

/// History from `first_index` on. Appends are the common case, while other
/// changes replace the suffix from this boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryDelta {
    pub first_index: usize,
    pub items: Vec<crate::history::HistoryItem>,
}

impl HistoryDelta {
    pub fn new(first_index: usize, items: Vec<crate::history::HistoryItem>) -> Self {
        Self { first_index, items }
    }
}

/// Events emitted by the engine. The UI consumes these to update its display.
///
/// Most variants are fire-and-forget. The exception is `RequestPermission`,
/// which carries a `request_id` that the UI must eventually reply to via
/// `UiCommand::PermissionDecision`.
///
/// Event ordering within a turn:
///   Ready → (ReasoningPart* → Text* → ToolCallDraft* → tool-lifecycle)*
///         → TurnError? → TurnComplete
///
/// tool-lifecycle is one of:
///   ToolRejected
///   RequestPermission → approved: ToolStarted → ToolOutput* → ToolFinished
///   RequestPermission → denied: no further engine event
///   ToolStarted → ToolOutput* → ToolFinished
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EngineEvent {
    /// A native agent process serving the session across turns. It is
    /// `working` while a turn is open or native work outlives one; controls
    /// remain session-scoped while it is `active`.
    NativeSessionState {
        session_id: String,
        active: bool,
        working: bool,
    },

    NativeSessionEvent {
        session_id: String,
        event: Box<EngineEvent>,
    },

    AgentUpdated {
        session_id: String,
        agent: Box<crate::AgentInfo>,
    },

    /// The engine could not apply the user action `action`.
    ActionFailed { action: ActionId, error: String },

    /// The shell commands the native session runs, replacing the previous list.
    NativeProcesses { processes: Vec<NativeProcess> },

    /// The notes the native session holds until the steps before them
    /// finish, in the order they will join the history, replacing the
    /// previous list. Each one later arrives in `HistoryAppended`.
    NativeHeldNotes { notes: Vec<crate::HistoryNote> },

    AgentOutput {
        session_id: String,
        agent_id: String,
        generation: u64,
        event: Box<EngineEvent>,
    },

    /// Engine has initialized and is ready to accept commands.
    Ready,

    /// Engine needs user permission before executing a tool.
    RequestPermission {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
        /// The name permission rules match.
        tool_name: String,
        /// The provider that runs this tool natively, when it is not smelt's.
        provider: Option<String>,
        /// The agent's own tool for a call it runs natively, even when
        /// `tool_name` is a smelt tool.
        native: Option<NativeTool>,
        args: HashMap<String, serde_json::Value>,
        called_at_ms: u64,
        /// Styled summary of the pending call - the dialog body header.
        summary: StyledLines,
        /// The access the permission policy resolved for this call.
        access: Access,
    },

    /// The conversation's context size, counted without an LLM call.
    ContextTokens { tokens: u32 },

    /// The models the agent of `provider` offers changed. The host reads
    /// them from the agent's model cache.
    AgentModelsChanged { provider: String },

    /// A native agent compacts its own context. smelt only reports it: the
    /// agent owns the summary and the canonical history is unchanged.
    NativeCompaction { state: NativeCompaction },

    /// Request audit persistence failed. The turn can continue, but request
    /// inspection for this attempt may be incomplete.
    RequestAuditError { message: String },

    /// Incremental text token from a background `UiCommand::EngineAsk` request.
    /// The final `EngineAskResponse` still carries the full assistant message.
    EngineAskDelta { id: u64, delta: String },

    /// Discard only this auxiliary request's current streamed draft.
    EngineAskDraftRejected { id: u64 },

    /// Response to a `UiCommand::EngineAsk` request. On success
    /// `error` is `None` and `message` is the assistant reply in the
    /// normal `protocol::Message` shape. On failure `error` carries a
    /// typed classification and `message` is absent.
    EngineAskResponse {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        message: Option<Message>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        error: Option<ModelError>,
    },

    /// A native agent entered a host-visible interaction mode.
    NativeModeChanged { turn_id: u64, mode: AgentMode },

    /// Cancel host-owned evaluation, execution, and interaction UI for one call.
    ToolExecutionCancelled {
        turn_id: u64,
        invocation_id: InvocationId,
    },

    /// Request preparation failed before the provider started.
    TurnPreparationError {
        turn_id: u64,
        session_id: String,
        message: String,
    },

    /// Engine is shutting down.
    Shutdown { reason: Option<String> },

    /// Engine needs the TUI to execute a Lua-defined tool.
    ToolDispatch {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
        tool_name: String,
        args: HashMap<String, serde_json::Value>,
    },

    /// Engine asks the TUI to evaluate a Lua tool's metadata
    /// callbacks (`summary`, `prepare`, `preflight`) for a
    /// specific invocation. The TUI replies with
    /// `UiCommand::ToolEvaluationResponse`, after which the engine
    /// resumes the standard Allow / Deny / Ask flow.
    ToolEvaluationRequest {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
        tool_name: String,
        args: HashMap<String, serde_json::Value>,
        mode: AgentMode,
    },

    /// Result of a core-tool side call requested by Lua via
    /// `smelt.tools.call`. Streamed back so the suspended Lua coroutine
    /// can resume with the tool's output.
    CoreToolResult {
        request_id: u64,
        content: String,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        metadata: Option<serde_json::Value>,
    },

    /// What the running turn reports.
    #[serde(untagged)]
    Turn(TurnEvent),
}

/// What a turn reports while it runs: its streamed output, its tool calls,
/// the history it commits, and how it ends. Every backend speaks it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TurnEvent {
    /// A complete non-streamed reasoning part.
    Reasoning {
        kind: ReasoningKind,
        title: Option<String>,
        content: String,
    },

    /// A provider started a structured reasoning part.
    ReasoningPartStarted { id: String, kind: ReasoningKind },

    /// Incremental reasoning content. Summary deltas may also expose a parsed
    /// thinking title while their transcript body remains buffered.
    ReasoningPartDelta {
        id: String,
        kind: ReasoningKind,
        delta: String,
        title: Option<String>,
    },

    /// A structured reasoning part completed. Raw parts were already streamed;
    /// summary parts are committed from this normalized title and body.
    ReasoningPartFinished {
        id: String,
        kind: ReasoningKind,
        title: Option<String>,
        content: String,
    },

    /// Accept the current main-response draft after provider validation.
    ResponseDraftAccepted,

    /// Discard the current provider attempt's speculative text, reasoning, and tools.
    ResponseDraftRejected,

    /// Streamed assistant text (may arrive in chunks).
    Text { content: String },

    /// Incremental text token from the LLM (streaming delta).
    TextDelta { delta: String },

    /// Provider has started streaming a speculative tool call. This is display-only;
    /// execution still waits for the final tool call in the completed LLM response.
    ToolCallDraftStarted {
        stream_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        /// The provider runs the call itself, so smelt's tool preflight never
        /// sees it.
        native: bool,
    },

    /// Incremental argument fragment for a speculative tool call.
    ToolCallDraftDelta {
        stream_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        delta: String,
    },

    /// Provider has finished streaming the speculative tool call arguments.
    ToolCallDraftFinished {
        stream_id: String,
        call_id: String,
        tool_name: String,
        arguments: String,
    },

    /// The steers `ids` were committed to canonical history as `delta`.
    Steered {
        turn_id: u64,
        ids: Vec<SteerId>,
        delta: HistoryDelta,
    },

    /// The steers `ids` were withdrawn and never join the conversation.
    Withdrawn { turn_id: u64, ids: Vec<SteerId> },

    /// A tool call has started.
    ToolStarted {
        invocation_id: InvocationId,
        call_id: String,
        /// The name the call is shown under; see `displayed_tool_name`.
        tool_name: String,
        args: HashMap<String, serde_json::Value>,
        called_at_ms: u64,
    },

    /// One newline-stripped stdout or stderr line from a running tool.
    /// Consumers insert a single `\n` between consecutive events.
    ToolOutput {
        invocation_id: InvocationId,
        call_id: String,
        line: String,
    },

    /// A tool call has finished.
    ToolFinished {
        /// Same name as on `ToolStarted`.
        tool_name: String,
        invocation_id: InvocationId,
        call_id: String,
        result: ToolOutcome,
        elapsed_ms: Option<u64>,
    },

    /// A tool call was denied, or could not run, so it never started.
    /// Carries the full call shape, so a UI that showed nothing of it yet can
    /// show it whole.
    ToolRejected {
        invocation_id: InvocationId,
        call_id: String,
        tool_name: String,
        args: HashMap<String, serde_json::Value>,
        result: ToolOutcome,
        elapsed_ms: Option<u64>,
        called_at_ms: u64,
    },

    /// Token usage update after an LLM call.
    TokenUsage(RequestUsage),

    /// LLM call failed, engine is retrying.
    Retrying { delay_ms: u64, attempt: u32 },

    /// Append-only committed history delta. The boundary is always canonical,
    /// even when the provider is operating on compacted model-visible history.
    HistoryAppended { turn_id: u64, delta: HistoryDelta },

    /// Canonical suffix replacement after a non-append engine history change.
    /// Synthetic checkpoint items are never included in this payload.
    HistoryUpdated { turn_id: u64, update: HistoryDelta },

    /// The agent turn completed (successfully or after cancellation). The
    /// engine commits none of the turn's steers after it: a steer it did not
    /// report `Steered` returns to the host.
    TurnComplete {
        turn_id: u64,
        /// Final canonical suffix replacement when completion must repair or
        /// persist state that may have missed prior deltas. Normal append-only
        /// turns use `HistoryAppended` and leave this absent.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        history: Option<HistoryDelta>,
        meta: Option<TurnMeta>,
    },

    /// The agent turn ended with an error.
    TurnError {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        kind: Option<ModelErrorKind>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        retry_at_ms: Option<u64>,
    },
}

impl From<TurnEvent> for EngineEvent {
    fn from(event: TurnEvent) -> Self {
        Self::Turn(event)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartTurnInput {
    User {
        content: Content,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        display: Option<String>,
        /// Whether `display` is a slash-command invocation rather than ordinary input.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        command: bool,
        /// Original submission time, when captured by the frontend.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_placement: Option<crate::history::ImagePlacement>,
    },
    Note {
        note: crate::history::HistoryNote,
    },
}

impl From<Content> for StartTurnInput {
    fn from(content: Content) -> Self {
        Self::user(content)
    }
}

impl From<&str> for StartTurnInput {
    fn from(text: &str) -> Self {
        Self::user(Content::text(text))
    }
}

impl From<String> for StartTurnInput {
    fn from(text: String) -> Self {
        Self::user(Content::text(text))
    }
}

impl StartTurnInput {
    pub fn user(content: Content) -> Self {
        Self::User {
            content,
            display: None,
            command: false,
            sent_at_ms: None,
            image_placement: None,
        }
    }

    pub fn user_with_display(content: Content, display: impl Into<String>) -> Self {
        Self::User {
            content,
            display: Some(display.into()),
            command: false,
            sent_at_ms: None,
            image_placement: None,
        }
    }

    pub fn user_command(content: Content, display: impl Into<String>) -> Self {
        Self::User {
            content,
            display: Some(display.into()),
            command: true,
            sent_at_ms: None,
            image_placement: None,
        }
    }

    pub fn with_image_placement(
        mut self,
        placement: Option<crate::history::ImagePlacement>,
    ) -> Self {
        if let Self::User {
            image_placement, ..
        } = &mut self
        {
            *image_placement = placement;
        }
        self
    }

    pub fn with_sent_at_ms(mut self, timestamp_ms: u64) -> Self {
        if let Self::User { sent_at_ms, .. } = &mut self {
            *sent_at_ms = Some(timestamp_ms);
        }
        self
    }

    pub fn sent_at_ms(&self) -> Option<u64> {
        match self {
            Self::User { sent_at_ms, .. } => *sent_at_ms,
            Self::Note { .. } => None,
        }
    }

    pub fn note(note: crate::history::HistoryNote) -> Self {
        Self::Note { note }
    }

    pub fn provider_content(&self) -> Content {
        match self {
            Self::User { content, .. } => content.clone(),
            Self::Note { note } => Content::text(note.to_model_text()),
        }
    }

    pub fn note_ref(&self) -> Option<&crate::history::HistoryNote> {
        match self {
            Self::User { .. } => None,
            Self::Note { note } => Some(note),
        }
    }
}

/// Provider-visible history for a turn: the live context since the last
/// compaction.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelHistorySource {
    pub items: Vec<crate::history::HistoryItem>,
    pub coordinates: ModelHistoryCoordinates,
}

impl ModelHistorySource {
    pub fn items(items: Vec<crate::history::HistoryItem>) -> Self {
        Self {
            items,
            coordinates: ModelHistoryCoordinates::canonical(),
        }
    }

    pub fn projected_items(
        items: Vec<crate::history::HistoryItem>,
        coordinates: ModelHistoryCoordinates,
    ) -> Self {
        Self { items, coordinates }
    }

    pub fn requested_len(&self) -> usize {
        self.items.len()
    }
}

/// Project and user instruction files (`AGENTS.md` and friends) rendered for
/// the system prompt, with the files the text came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instructions {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PathBuf>,
}

impl From<&str> for Instructions {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            files: Vec::new(),
        }
    }
}

/// Native agent preset (or explicit replacement) and host-owned additions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativeSystemPrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_prompt: Option<String>,
    pub append: String,
    /// Instruction files already in `append`. The native agent must not
    /// load them again through its own memory discovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_files: Vec<PathBuf>,
}

/// Environment variables that tie a shell to the session and turn that
/// spawned it, so `smelt session complete` reaches the right control socket.
pub const CONTROL_SOCKET_ENV: &str = "SMELT_CONTROL_SOCKET";
pub const CONTROL_SESSION_ENV: &str = "SMELT_SESSION_ID";
pub const CONTROL_TURN_ENV: &str = "SMELT_TURN_ID";
pub const CONTROL_ENV_KEYS: [&str; 3] = [CONTROL_SOCKET_ENV, CONTROL_SESSION_ENV, CONTROL_TURN_ENV];

/// Payload for [`UiCommand::StartTurn`]. Boxed at the variant so the
/// enum stays small - the other variants are channel-frequent
/// (`Steer`, `Cancel`, `PermissionDecision`, …) while StartTurn carries
/// once-per-turn request metadata and a provider-history source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartTurnPayload {
    pub turn_id: u64,
    pub input: StartTurnInput,
    pub mode: AgentMode,
    /// Complete provider/model selection resolved at the dispatch boundary.
    pub model_target: ModelTarget,
    /// Runtime policy snapshot that remains stable for this turn.
    pub request_config: RequestRuntimeConfig,
    pub reasoning_effort: ReasoningEffort,
    /// Accelerated-inference preference; the provider filters it against the target capability.
    #[serde(default)]
    pub fast_mode: bool,
    /// Session-control identity for the agent process, so shells it runs can
    /// call `smelt session complete`. Captured at dispatch like a smelt shell's.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub control_env: HashMap<String, String>,
    pub history: crate::TurnHistory,
    /// Stable identity for storage and provider cache routing.
    pub session_id: String,
    /// Directory for this session's files, such as native plans.
    pub artifact_dir: std::path::PathBuf,
    /// Do not persist agent-backend conversations or session links for this turn.
    #[serde(default)]
    pub ephemeral: bool,
    /// The system prompt of a model smelt runs itself.
    pub system_prompt: String,
    /// What an agent backend appends to, or puts in place of, its own prompt.
    #[serde(default)]
    pub native_prompt: NativeSystemPrompt,
    /// Which of `tools` the frontend can run.
    #[serde(default)]
    pub tool_visibility: ToolVisibility,
    /// Every tool registered in Lua, before `tool_visibility` filters them:
    /// an agent backend resolves which native tools they replace first. The
    /// engine offers the visible ones to the model and sends their calls back
    /// to the frontend as `ToolDispatch`.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<ToolDef>,
}

/// Complete frontend-owned context that changes with Lua project configuration.
///
/// Cwd transitions publish this as one ordered command so an active turn cannot
/// observe a new cwd with stale prompt inputs or plugin tool definitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProjectContext {
    pub cwd: PathBuf,
    pub system_prompt: String,
    pub tools: Vec<ToolDef>,
}

/// A shell command a native agent runs inside its own process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeProcess {
    pub id: String,
    pub command: String,
    pub started_at_ms: u64,
    /// Whether the agent left it running rather than waiting for it.
    pub background: bool,
    /// The agent that runs it, when that is not the session's main agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The tool call that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// The end of what it printed so far.
    pub output: String,
}

/// Commands sent from the UI to the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UiCommand {
    StopAgent {
        session_id: String,
        agent_id: String,
        action: ActionId,
    },
    /// Stop a speculative summary whose source history is no longer current.
    CancelSummary { id: u64 },
    /// End the native session: stop its agent process and everything it runs.
    /// `Cancel` only cancels the turn.
    EndNativeSession,
    /// Read the latest output of a shell command of the native session.
    ReadNativeProcess { session_id: String, id: String },
    /// Stop a shell command of the native session.
    StopNativeProcess {
        session_id: String,
        id: String,
        action: ActionId,
    },
    /// Leave the work tool call `call_id` of the native session's main agent
    /// waits for, a shell command or an agent, running in the background, so
    /// its turn continues without it.
    BackgroundNativeCall {
        session_id: String,
        call_id: String,
        action: ActionId,
    },
    /// Start a new agent turn.
    StartTurn(Box<StartTurnPayload>),

    /// Inject a message into the active turn (steering / type-ahead).
    Steer { id: SteerId, input: StartTurnInput },

    /// Take back steers the engine has not committed. It answers those it
    /// withdrew with `Withdrawn`; the others are `Steered`, or end with the turn.
    Withdraw { ids: Vec<SteerId> },

    /// Reply to a `RequestPermission` event.
    PermissionDecision {
        request_id: u64,
        approved: bool,
        message: Option<String>,
    },

    /// Append an item to the active turn's history before its next LLM request.
    AppendHistoryItem {
        append: crate::history::HistoryAppend,
    },

    /// Change the active agent mode while the engine is running. This is
    /// separate from the synthetic mode-change history note: permission
    /// decisions must observe the runtime mode immediately, even mid-turn.
    SetMode { mode: AgentMode },

    /// Change reasoning effort while the engine is running.
    SetReasoningEffort { effort: ReasoningEffort },

    /// Toggle accelerated provider inference for subsequent requests.
    SetFastMode { enabled: bool },

    /// Apply an explicit user-selected target and fully assembled system prompt
    /// to the active turn at the next provider-request boundary. Ignored when no
    /// turn is active.
    SetTurnModel {
        target: Box<ModelTarget>,
        system_prompt: String,
    },

    /// Atomically replace the engine's frontend-owned project context.
    /// Active turns apply this before consuming the following tool result.
    UpdateAgentProjectContext(Box<AgentProjectContext>),

    /// One-shot LLM call initiated by Lua. The engine spawns a
    /// fire-and-forget request and returns the response as
    /// `EngineAskResponse`. The complete target and runtime policy are
    /// resolved by the frontend; `response_format` enforces a JSON schema
    /// when present; `reasoning_effort` controls effort (defaults to `Off`).
    /// Overflow handling is the caller's responsibility - context-window failures
    /// surface through `ModelError { kind = "context_window" }` and
    /// plugins compose retry strategy in Lua.
    EngineAsk {
        id: u64,
        system: String,
        messages: Vec<Message>,
        target: Box<ModelTarget>,
        request_config: RequestRuntimeConfig,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        response_format: Option<AskResponseFormat>,
        #[serde(default)]
        reasoning_effort: ReasoningEffort,
        /// Accelerated-inference preference; the provider filters it against the target capability.
        #[serde(default)]
        fast_mode: bool,
        /// Host tools of the session. When present, the request carries the
        /// tool section a main turn in `mode` sends, so it shares the main
        /// turn's prefix cache.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tools: Vec<ToolDef>,
        /// Agent mode that selects which of `tools` the request carries.
        #[serde(default)]
        mode: AgentMode,
        /// Stable per-session identifier. Used as OpenAI's
        /// `prompt_cache_key` so EngineAsk requests route to the same
        /// cache shard as the main turn.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session_id: String,
        /// Emit incremental text deltas as `EngineAskDelta` events.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stream: bool,
        /// Surface provider retry events on the main work indicator.
        /// Intended for foreground auxiliary work such as compaction.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        visible_retries: bool,
        /// The live session history `messages` continue.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inherited: Option<Box<InheritedHistory>>,
        #[serde(default)]
        reply: AskReply,
    },

    /// Result of a tool execution (response to `ToolDispatch`).
    ToolResult {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
        content: String,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        metadata: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        display_content: Vec<crate::message::ToolDisplayContent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<crate::message::ToolAttachment>,
    },

    /// Result of evaluating tool metadata and central permission policy
    /// (response to `EngineEvent::ToolEvaluationRequest`).
    ToolEvaluationResponse {
        request_id: u64,
        evaluation: ToolEvaluation,
    },

    /// Side-call from Lua to a core tool.
    /// The engine runs the named tool and replies with
    /// `EngineEvent::CoreToolResult`.
    CallCoreTool {
        request_id: u64,
        parent_invocation_id: InvocationId,
        parent_call_id: String,
        tool_name: String,
        args: HashMap<String, serde_json::Value>,
    },

    /// Cancel the current turn.
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projected_model_history_boundaries_map_to_canonical_history() {
        let coordinates = ModelHistoryCoordinates::projected(1, 24);

        assert_eq!(coordinates.canonical_index(0), 24);
        assert_eq!(coordinates.canonical_index(1), 24);
        assert_eq!(coordinates.canonical_index(2), 25);
    }

    #[test]
    fn a_delta_moves_to_canonical_history_without_the_summary_standing_in() {
        let coordinates = ModelHistoryCoordinates::projected(1, 24);
        let user = |text: &str| crate::history::HistoryItem::user(crate::Content::text(text));

        let snapshot =
            coordinates.canonical_delta(HistoryDelta::new(0, vec![user("summary"), user("kept")]));
        assert_eq!(snapshot, HistoryDelta::new(24, vec![user("kept")]));

        let append = coordinates.canonical_delta(HistoryDelta::new(2, vec![user("next")]));
        assert_eq!(append, HistoryDelta::new(25, vec![user("next")]));
    }

    #[test]
    fn projected_items_preserve_explicit_coordinates() {
        let coordinates = ModelHistoryCoordinates::projected(1, 24);
        let source = ModelHistorySource::projected_items(Vec::new(), coordinates);

        assert_eq!(source.coordinates, coordinates);
    }

    // ---- ToolExecutionMode defaults + rename ----

    #[test]
    fn tool_execution_mode_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_value(ToolExecutionMode::Sequential).unwrap(),
            json!("sequential")
        );
    }

    // ---- Decision ----

    #[test]
    fn decision_serializes_unit_variants_as_snake_case_strings() {
        assert_eq!(
            serde_json::to_value(Decision::Allow).unwrap(),
            json!("allow")
        );
        assert_eq!(serde_json::to_value(Decision::Ask).unwrap(), json!("ask"));
        assert_eq!(serde_json::to_value(Decision::Deny).unwrap(), json!("deny"));
    }

    #[test]
    fn decision_error_variant_serializes_with_rename_tag() {
        let v = serde_json::to_value(Decision::Error("boom".into())).unwrap();
        assert_eq!(v, json!({"error": "boom"}));
    }

    // ---- ToolDef defaults ----

    #[test]
    fn tool_def_deserialize_defaults_optional_fields() {
        let t: ToolDef = serde_json::from_value(json!({
            "name": "n",
            "description": "d",
            "parameters": {}
        }))
        .unwrap();
        assert!(t.modes.is_none());
        assert_eq!(t.execution_mode, ToolExecutionMode::Concurrent);
        assert!(!t.override_core);
    }

    #[test]
    fn tool_def_skip_serializing_none_modes() {
        let t = ToolDef {
            name: "n".into(),
            description: "d".into(),
            parameters: json!({}),
            modes: None,
            execution_mode: ToolExecutionMode::Concurrent,
            override_core: false,
            headless: true,
            claude_code: None,
        };
        let v = serde_json::to_value(&t).unwrap();
        assert!(v.get("modes").is_none());
    }

    // ---- ToolMetadata ----

    // ---- EngineEvent roundtrip sanity ----

    #[test]
    fn engine_event_token_usage_background_defaults_to_false_on_deserialize() {
        let v = json!({
            "TokenUsage": {
                "usage": {},
                "tokens_per_sec": null,
                "cost_usd": null,
            }
        });
        let e: EngineEvent = serde_json::from_value(v).unwrap();
        match e {
            EngineEvent::Turn(TurnEvent::TokenUsage(call)) => assert!(!call.background),
            _ => panic!("expected TokenUsage"),
        }
    }

    // ---- StartTurnPayload optional fields ----

    #[test]
    fn start_turn_payload_round_trips_canonical_request_values() {
        let target = ModelTarget {
            model: "m".into(),
            api_base: "https://example.test".into(),
            api_key: "secret".into(),
            provider_type: "openai".into(),
            provider: "openai".into(),
            config: crate::ModelConfig {
                tool_calling: Some(false),
                input_cost: Some(1.25),
                ..Default::default()
            },
            agent: None,
        };
        let request_config = RequestRuntimeConfig {
            cache_ttl_long: true,
            request_audit: crate::RequestAuditMode::Full,
        };
        let p = StartTurnPayload {
            turn_id: 1,
            input: StartTurnInput::user(Content::text("hi")),
            mode: AgentMode::read(),
            model_target: target.clone(),
            request_config,
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            control_env: Default::default(),
            history: crate::TurnHistory::default(),
            session_id: "s".into(),
            artifact_dir: std::path::PathBuf::from("/tmp"),
            ephemeral: false,
            system_prompt: String::new(),
            native_prompt: NativeSystemPrompt::default(),
            tool_visibility: ToolVisibility::Interactive,
            tools: vec![],
        };
        let v = serde_json::to_value(&p).unwrap();
        assert!(v["input"].get("display").is_none());
        assert!(v.get("tools").is_none());
        let decoded: StartTurnPayload = serde_json::from_value(v).unwrap();
        assert_eq!(decoded.model_target, target);
        assert_eq!(decoded.request_config, request_config);
    }

    #[test]
    fn engine_ask_and_turn_model_change_round_trip_canonical_values() {
        let target = ModelTarget {
            model: "ask-model".into(),
            api_base: "https://ask.example".into(),
            api_key: "ask-secret".into(),
            provider_type: "anthropic".into(),
            provider: "anthropic".into(),
            config: crate::ModelConfig {
                max_tokens: Some(2048),
                supports_reasoning: Some(true),
                ..Default::default()
            },
            agent: None,
        };
        let request_config = RequestRuntimeConfig {
            cache_ttl_long: false,
            request_audit: crate::RequestAuditMode::Summary,
        };
        let ask = UiCommand::EngineAsk {
            id: 7,
            system: "system".into(),
            messages: vec![Message::user(Content::text("question"))],
            target: Box::new(target.clone()),
            request_config,
            response_format: None,
            reasoning_effort: ReasoningEffort::High,
            fast_mode: false,
            tools: Vec::new(),
            mode: AgentMode::default(),
            session_id: "session".into(),
            stream: true,
            visible_retries: false,
            inherited: None,
            reply: AskReply::Any,
        };

        let decoded: UiCommand =
            serde_json::from_value(serde_json::to_value(ask).unwrap()).unwrap();
        match decoded {
            UiCommand::EngineAsk {
                target: decoded_target,
                request_config: decoded_config,
                ..
            } => {
                assert_eq!(*decoded_target, target);
                assert_eq!(decoded_config, request_config);
            }
            other => panic!("expected EngineAsk, got {other:?}"),
        }

        let switch = UiCommand::SetTurnModel {
            target: Box::new(target.clone()),
            system_prompt: "assembled system prompt".into(),
        };
        let decoded: UiCommand =
            serde_json::from_value(serde_json::to_value(switch).unwrap()).unwrap();
        match decoded {
            UiCommand::SetTurnModel {
                target: decoded_target,
                system_prompt,
            } => {
                assert_eq!(*decoded_target, target);
                assert_eq!(system_prompt, "assembled system prompt");
            }
            other => panic!("expected SetTurnModel, got {other:?}"),
        }
    }
}
