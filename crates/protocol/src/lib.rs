//! Wire-protocol and shared domain types between the engine and the UI.
//!
//! Layout:
//! - [`content`]: multipart message content (text + images)
//! - [`message`]: `Message`, `Role`, tool calls, tool outcomes
//! - [`mode`]: agent modes and reasoning effort levels
//! - [`note`]: stable markers for synthetic model-visible history notes
//! - [`usage`]: token usage, turn metadata, per-turn overrides
//! - [`event`]: the wire contract - `EngineEvent` and `UiCommand`
//! - [`feed`]: what a session tells the clients that follow it
//! - [`clock`]: monotonic and wall clocks, real and virtual
//! - [`log`]: leveled structured log events and a pluggable sink

pub mod agents;
pub mod ask;
pub use agents::{AgentCapabilities, AgentInfo, AgentOwner, AgentStatus};
pub mod clock;
pub mod content;
pub mod event;
pub mod feed;
pub mod history;
pub mod history_identity;
pub mod image;
pub mod log;
pub mod managed_usage;
pub mod message;
pub mod mode;
pub mod model;
pub mod note;
pub mod request_log;
pub mod session;
pub mod style;
pub mod usage;

pub use content::{Content, ContentPart};
pub use event::{
    Access, ActionId, AgentProjectContext, AskReply, AskResponseFormat, AskTask, Audience,
    ClaudeCodeToolPolicy, CompactionPrompt, CompactionState, Decision, EngineEvent, HistoryDelta,
    InheritedHistory, Instructions, InvocationId, ModelError, ModelErrorKind,
    ModelHistoryCoordinates, ModelHistorySource, NativeProcess, NativeSystemPrompt, NativeTool,
    ReasoningKind, StartTurnInput, StartTurnPayload, SteerId, ToolDef, ToolEvaluation,
    ToolExecutionMode, ToolMetadata, TurnEvent, UiCommand,
};
pub use history::{
    apply_history_append, classify_user_history_content, compaction_summary_content,
    displayed_tool_name, effective_mode_at, format_tokens, history_from_messages,
    history_item_from_user_content, history_item_message_count, history_to_messages,
    in_arrival_runs, plan_history_append, process_name, replace_last_note_kind,
    transcript_block_kind_matches_history_item, AssistantStep, BackgroundOutcome, DeliveryChannel,
    DeliveryEvent, HistoryAppend, HistoryAppendPlan, HistoryAppendPolicy, HistoryAppendResult,
    HistoryAppendView, HistoryItem, HistoryNote, HistoryNoteKind, HistoryNoteProjection,
    HistoryTailBudget, JobTermination, ToolInvocation, UserHistoryContent,
    COMPACTION_SUMMARY_PREFIX, DEFAULT_CONTEXT_NOTE_NAME,
};
pub use history_identity::{CheckpointIdentity, HistoryChain, HistoryIdentity, TurnHistory};
pub use message::{
    json_value_dynamic_retained_bytes, json_value_retained_bytes,
    supports_image_tool_attachment_mime, supports_tool_attachment_mime,
    validate_tool_display_content, validate_tool_display_field_names, validate_tool_metadata,
    FunctionCall, Message, ReasoningBlock, Role, ToolAttachment, ToolAttachmentModality, ToolCall,
    ToolDisplayContent, ToolOutcome, ToolResultValidationError, IMAGE_TOOL_ATTACHMENT_MIME_TYPES,
    TOOL_DISPLAY_CONTENT_MAX_FIELDS, TOOL_DISPLAY_CONTENT_MAX_NAME_BYTES,
    TOOL_DISPLAY_METADATA_FIELDS, TOOL_METADATA_MAX_BYTES, TOOL_METADATA_MAX_DEPTH,
    TOOL_METADATA_MAX_KEY_BYTES, TOOL_METADATA_MAX_NODES,
};
pub use mode::{AgentMode, ReasoningEffort};
pub use model::{
    AgentCommand, ModelCatalogMetadata, ModelConfig, ModelMetadata, ModelTarget, RequestAuditMode,
    RequestRuntimeConfig, ACP_DEFAULT_MODEL,
};
pub use note::{
    context_note, delivery_note, mode_change_note, AGENT_NOTE_PREFIX, CONTEXT_NOTE_PREFIX,
    DELIVERY_NOTE_PREFIXES, MODE_NOTE_PREFIX, PROCESS_NOTE_PREFIX,
};
pub use style::{SpanStyle, StyledLines, StyledSpan};
pub use usage::{
    ModelConfigOverrides, RequestUsage, ThinkingBudgets, TokenUsage, TurnMeta, UsageBy, UsageQuery,
    UsageTotal,
};
