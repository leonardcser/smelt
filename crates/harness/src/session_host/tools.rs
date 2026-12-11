//! Smelt's own tools: the engine asks the frontend to judge and run them,
//! and Lua does both.

use std::collections::HashMap;

use protocol::{InvocationId, UiCommand};
use serde_json::Value;

use super::SessionFrontend;
use protocol::ToolOutcome;
use smelt_core::lua::{
    TaskDriveOutput, TaskScope, ToolCallIds, ToolEnv, ToolEvaluationRequest, ToolExecResult,
    ToolInvocationContext,
};
use smelt_core::runtime::Core;

/// Judges a call the engine is about to make: Lua prepares its metadata,
/// maybe in a task, then decides it.
pub fn evaluate(
    frontend: &mut impl SessionFrontend,
    request_id: u64,
    invocation_id: InvocationId,
    tool_name: String,
    args: HashMap<String, Value>,
    mode: protocol::AgentMode,
) {
    let lua = frontend.lua();
    if lua.has_tool(&tool_name) && !lua.tool_available_for(&tool_name, frontend.tool_visibility()) {
        frontend
            .core()
            .engine
            .send(UiCommand::ToolEvaluationResponse {
                request_id,
                evaluation: protocol::ToolEvaluation {
                    decision: protocol::Decision::Deny,
                    metadata: protocol::ToolMetadata::default(),
                },
            });
        return;
    }
    let request = ToolEvaluationRequest {
        scope: smelt_core::lua::current_task_scope().unwrap_or(TaskScope::Turn),
        request_id,
        invocation_id,
        tool_name,
        args,
        mode,
    };
    let now = frontend.core().clock.instant_now();
    match frontend.lend(|| lua.evaluate_tool_metadata(&request, now)) {
        Ok(Some(metadata)) => decide(frontend, request, metadata),
        // A task prepares the metadata; `apply_task_outputs` decides it.
        Ok(None) => {}
        Err(error) => decide(
            frontend,
            request,
            protocol::ToolMetadata {
                preflight_error: Some(error),
                ..Default::default()
            },
        ),
    }
}

fn decide(
    frontend: &mut impl SessionFrontend,
    request: ToolEvaluationRequest,
    metadata: protocol::ToolMetadata,
) {
    let lua = frontend.lua();
    let evaluation = frontend.lend(|| lua.decide_tool(&request, metadata));
    frontend
        .core()
        .engine
        .send(UiCommand::ToolEvaluationResponse {
            request_id: request.request_id,
            evaluation,
        });
}

/// Runs a call the engine dispatched. A handler that yields finishes in a
/// task, through [`apply_task_outputs`].
pub fn dispatch(
    frontend: &mut impl SessionFrontend,
    request_id: u64,
    invocation_id: InvocationId,
    call_id: String,
    tool_name: String,
    args: HashMap<String, Value>,
) {
    let lua = frontend.lua();
    if lua.has_tool(&tool_name) && !lua.tool_available_for(&tool_name, frontend.tool_visibility()) {
        let invocation = lua.tool_invocation_context(&tool_name, invocation_id, request_id);
        let message = format!("tool not available without a terminal: {tool_name}");
        send_result(
            frontend.core(),
            invocation,
            call_id,
            ToolOutcome::error(message),
        );
        return;
    }
    let mode = frontend.core().config.mode.clone();
    let session_id = frontend.session_id();
    let artifact_dir = frontend.artifact_dir();
    let now = frontend.core().clock.instant_now();
    let (invocation, result) = frontend.lend(|| {
        lua.execute_tool_with_context(
            &tool_name,
            &args,
            ToolCallIds {
                invocation_id,
                request_id,
                call_id: &call_id,
            },
            ToolEnv {
                mode,
                session_id: &session_id,
                artifact_dir: &artifact_dir,
            },
            now,
        )
    });
    if let ToolExecResult::Immediate(outcome) = result {
        frontend.tool_completed(invocation, call_id, outcome);
    }
}

/// Finishes what Lua tasks produced: tool results and evaluations.
pub fn apply_task_outputs(frontend: &mut impl SessionFrontend, outputs: Vec<TaskDriveOutput>) {
    for output in outputs {
        match output {
            TaskDriveOutput::ToolComplete {
                invocation,
                call_id,
                outcome,
            } => frontend.tool_completed(invocation, call_id, outcome),
            TaskDriveOutput::ToolEvaluated { request, result } => {
                let lua = frontend.lua();
                let metadata = frontend.lend(|| lua.finish_tool_evaluation(&request, result));
                decide(frontend, *request, metadata);
            }
            TaskDriveOutput::NotifyError(message) => frontend.task_failed(message),
        }
    }
}

/// Hands a Lua tool the result of a core tool it called.
pub fn resolve_core_tool(
    frontend: &mut impl SessionFrontend,
    request_id: u64,
    content: String,
    is_error: bool,
    metadata: Option<Value>,
) {
    let lua = frontend.lua();
    frontend.lend(|| lua.resolve_core_tool_call(request_id, content, is_error, metadata));
}

/// Sends a tool's result to the engine.
pub fn send_result(
    core: &mut Core,
    invocation: ToolInvocationContext,
    call_id: String,
    outcome: ToolOutcome,
) {
    let ToolOutcome {
        content,
        is_error,
        metadata,
        display_content,
        attachments,
    } = outcome;
    core.engine.send(UiCommand::ToolResult {
        request_id: invocation.request_id,
        invocation_id: invocation.invocation_id,
        call_id,
        content,
        is_error,
        metadata,
        display_content,
        attachments,
    });
}
