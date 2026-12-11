//! What every frontend does with an engine event, before showing it.

use protocol::TurnEvent;
use std::rc::Rc;

use protocol::{EngineEvent, InvocationId};

use super::SessionFrontend;

/// Applies the bookkeeping `event` needs under every frontend: Lua tool
/// state, spawned agents, native processes, failed actions, and the calls
/// the engine asks the host to run. Returns whether nothing else needs it.
pub fn apply<F: SessionFrontend>(frontend: &mut F, event: &EngineEvent) -> bool {
    if let EngineEvent::AgentOutput { event, .. } = event {
        if let EngineEvent::Turn(TurnEvent::ToolFinished { invocation_id, .. })
        | EngineEvent::Turn(TurnEvent::ToolRejected { invocation_id, .. }) = event.as_ref()
        {
            frontend.lua().release_tool_preparation(*invocation_id);
        }
    }
    if frontend.core().observe_agent_event(event) {
        return true;
    }
    match event {
        EngineEvent::Turn(TurnEvent::ToolFinished { invocation_id, .. })
        | EngineEvent::Turn(TurnEvent::ToolRejected { invocation_id, .. }) => {
            frontend.lua().release_tool_preparation(*invocation_id);
            false
        }
        EngineEvent::NativeProcesses { processes } => {
            frontend.core().set_native_processes(processes.clone());
            true
        }
        EngineEvent::ActionFailed { action, error } => {
            if let Some(message) = frontend.core().action_failed(*action, error) {
                frontend.error(message);
            }
            true
        }
        EngineEvent::ToolDispatch {
            request_id,
            invocation_id,
            call_id,
            tool_name,
            args,
        } => {
            super::tools::dispatch(
                frontend,
                *request_id,
                *invocation_id,
                call_id.clone(),
                tool_name.clone(),
                args.clone(),
            );
            true
        }
        EngineEvent::ToolEvaluationRequest {
            request_id,
            invocation_id,
            tool_name,
            args,
            mode,
            ..
        } => {
            super::tools::evaluate(
                frontend,
                *request_id,
                *invocation_id,
                tool_name.clone(),
                args.clone(),
                mode.clone(),
            );
            true
        }
        EngineEvent::CoreToolResult {
            request_id,
            content,
            is_error,
            metadata,
        } => {
            super::tools::resolve_core_tool(
                frontend,
                *request_id,
                content.clone(),
                *is_error,
                metadata.clone(),
            );
            true
        }
        _ => false,
    }
}

/// Stops the Lua work of a call the engine cancelled, and settles the
/// confirmations it was waiting on.
pub fn cancel_call<F: SessionFrontend>(frontend: &mut F, invocation_id: InvocationId) {
    frontend.lua().cancel_tool_tasks(invocation_id);
    let core = frontend.core();
    for handle_id in core.confirms.cancel_invocation(invocation_id) {
        core.signals.emit_dyn(
            "confirm_resolved",
            Rc::new(smelt_core::signals::ConfirmResolved {
                handle_id,
                decision: "cancelled".into(),
            }),
        );
    }
}
