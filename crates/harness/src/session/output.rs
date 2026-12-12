//! Observations a client can render. A request to execute a tool, run a
//! callback or decide policy never crosses this boundary, even in child output.

use protocol::{EngineEvent, TurnEvent};

/// A backend-independent turn, or a report about work alongside it. The
/// serialized shape is the headless JSON stream.
#[derive(Debug, serde::Serialize)]
pub enum SessionOutput {
    Ready,
    Shutdown {
        reason: Option<String>,
    },
    ContextTokens {
        tokens: u32,
    },
    AgentModelsChanged {
        provider: String,
    },
    AgentUpdated {
        session_id: String,
        agent: Box<protocol::AgentInfo>,
    },
    AgentOutput {
        session_id: String,
        agent_id: String,
        generation: u64,
        event: Box<Self>,
    },
    ActionFailed {
        action: protocol::ActionId,
        error: String,
    },
    NativeSessionState {
        session_id: String,
        active: bool,
        working: bool,
    },
    NativeProcesses {
        processes: Vec<protocol::NativeProcess>,
    },
    NativeHeldNotes {
        notes: Vec<protocol::HistoryNote>,
    },
    NativeCompaction {
        state: protocol::NativeCompaction,
    },
    NativeModeChanged {
        turn_id: u64,
        mode: protocol::AgentMode,
    },
    RequestAuditError {
        message: String,
    },
    EngineAskDelta {
        id: u64,
        delta: String,
    },
    EngineAskDraftRejected {
        id: u64,
    },
    EngineAskResponse {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<protocol::Message>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<protocol::ModelError>,
    },
    ToolExecutionCancelled {
        turn_id: u64,
        invocation_id: protocol::InvocationId,
    },
    TurnPreparationError {
        turn_id: u64,
        session_id: String,
        message: String,
    },
    #[serde(untagged)]
    Turn(TurnEvent),
}

impl SessionOutput {
    pub(super) fn from_event(event: EngineEvent) -> Option<Self> {
        use EngineEvent as E;
        Some(match event {
            E::Turn(turn) => Self::Turn(turn),
            E::Ready => Self::Ready,
            E::Shutdown { reason } => Self::Shutdown { reason },
            E::ContextTokens { tokens } => Self::ContextTokens { tokens },
            E::AgentModelsChanged { provider } => Self::AgentModelsChanged { provider },
            E::AgentUpdated { session_id, agent } => Self::AgentUpdated { session_id, agent },
            E::AgentOutput {
                session_id,
                agent_id,
                generation,
                event,
            } => Self::AgentOutput {
                session_id,
                agent_id,
                generation,
                event: Box::new(Self::from_event(*event)?),
            },
            E::ActionFailed { action, error } => Self::ActionFailed { action, error },
            E::NativeSessionState {
                session_id,
                active,
                working,
            } => Self::NativeSessionState {
                session_id,
                active,
                working,
            },
            E::NativeProcesses { processes } => Self::NativeProcesses { processes },
            E::NativeHeldNotes { notes } => Self::NativeHeldNotes { notes },
            E::NativeCompaction { state } => Self::NativeCompaction { state },
            E::NativeModeChanged { turn_id, mode } => Self::NativeModeChanged { turn_id, mode },
            E::RequestAuditError { message } => Self::RequestAuditError { message },
            E::EngineAskDelta { id, delta } => Self::EngineAskDelta { id, delta },
            E::EngineAskDraftRejected { id } => Self::EngineAskDraftRejected { id },
            E::EngineAskResponse { id, message, error } => {
                Self::EngineAskResponse { id, message, error }
            }
            E::ToolExecutionCancelled {
                turn_id,
                invocation_id,
            } => Self::ToolExecutionCancelled {
                turn_id,
                invocation_id,
            },
            E::TurnPreparationError {
                turn_id,
                session_id,
                message,
            } => Self::TurnPreparationError {
                turn_id,
                session_id,
                message,
            },
            E::NativeSessionEvent { .. }
            | E::ToolDispatch { .. }
            | E::ToolEvaluationRequest { .. }
            | E::CoreToolResult { .. }
            | E::RequestPermission { .. } => return None,
        })
    }
}
