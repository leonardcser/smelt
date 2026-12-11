//! Typed callbacks from the engine task to the frontend host. Request/reply
//! variants carry their own `oneshot::Sender<Reply>` so correlation is the
//! channel handle instead of an integer id and lookup table. Host callbacks
//! share the ordered [`crate::EngineOutput`] queue with protocol events.
//!
//! Why not put these on [`protocol::EngineEvent`] / [`protocol::UiCommand`]?
//! Those types are `Serialize` for JSON output and persistence; an embedded
//! `oneshot::Sender` is neither serializable nor meaningful across process
//! boundaries. Keeping host RPCs outside the protocol surface also avoids a
//! pending map and paired `*Response` variants on `UiCommand`.

use protocol::{Message, ModelHistoryCoordinates};
use smelt_kernel::{PreparedRequestMessages, RequestDecision};
use tokio::sync::oneshot;

/// The host's answer to a request hook.
#[derive(Debug)]
pub struct RequestReply {
    pub decision: RequestDecision,
    /// Where a replacement history sits in the session's history.
    pub coordinates: ModelHistoryCoordinates,
}

impl From<RequestDecision> for RequestReply {
    /// A replacement, if any, that is the session's whole history.
    fn from(decision: RequestDecision) -> Self {
        Self {
            decision,
            coordinates: ModelHistoryCoordinates::canonical(),
        }
    }
}

/// One callback from the engine to the frontend host. Request/reply variants
/// carry their originating turn, which the host validates before running hooks.
/// They fall back to their default when the host drops `reply` without sending.
pub enum HostCall {
    /// Evaluate an agent's native tool call against the frontend's permission
    /// policy. The agent remains responsible for execution; this callback
    /// never dispatches it.
    NativeToolEvaluation {
        turn_id: u64,
        session_id: String,
        call: crate::NativeToolCall,
        mode: protocol::AgentMode,
        reply: oneshot::Sender<protocol::ToolEvaluation>,
    },

    /// A native backend must import the turn's history, which it received
    /// only as `identity`. The host replies with the items of that history,
    /// or an error once its history no longer matches `identity`.
    ModelHistory {
        turn_id: u64,
        identity: protocol::HistoryIdentity,
        reply: oneshot::Sender<Result<protocol::ModelHistorySource, String>>,
    },

    /// Run `smelt.engine.on_response` hooks against
    /// the assembled assistant message. `Some(msg)` replaces it before
    /// it's pushed to history; `None` keeps the original.
    ProviderResponse {
        turn_id: u64,
        message: Message,
        reply: oneshot::Sender<Option<Message>>,
    },

    /// Engine hit a context-window error mid-turn. The host's registered
    /// recovery hook (`smelt.engine.on_context_limit`) is invoked with
    /// the conversation up to that point and returns a shorter
    /// conversation to retry with. Both replacement variants swap the engine's
    /// history (excluding the system prompt at index 0) and re-run the loop;
    /// `Continue` (no hook registered, hook returned nil, or hook failed)
    /// aborts the turn with the existing `TurnError`; `Abort(message)`
    /// aborts with a host-provided terminal error.
    RecoverFromContextLimit {
        turn_id: u64,
        messages: Vec<Message>,
        reply: oneshot::Sender<RequestReply>,
    },

    /// Append a provider request audit row through the host's session writer.
    RequestAudit {
        /// The session whose request this was; a host showing another session drops it.
        session_id: String,
        entry: Box<protocol::request_log::RequestLogEntry>,
        payload_mode: protocol::request_log::RequestAuditPayloadMode,
    },

    /// Engine is about to send a model request. The host may replace
    /// the conversation before the request is sent. `messages.model()`
    /// excludes the system prompt, while `messages.wire()` is shared with
    /// the provider call when the hook leaves history unchanged.
    PrepareRequest {
        turn_id: u64,
        messages: PreparedRequestMessages,
        estimated_tokens: u32,
        reply: oneshot::Sender<RequestReply>,
    },
}
