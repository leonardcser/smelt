//! The tools of smelt: the engine asks the session to judge and run them, and
//! Lua does both.

use std::collections::HashMap;

use protocol::{InvocationId, UiCommand};
use serde_json::Value;

use super::Session;
use protocol::ToolOutcome;
use smelt_core::lua::{
    TaskDriveOutput, TaskScope, ToolCallIds, ToolEnv, ToolEvaluationRequest, ToolExecResult,
    ToolInvocationContext,
};
use smelt_core::part::Part;

impl Session {
    /// Judges a call the engine is about to make: Lua prepares its metadata,
    /// maybe in a task, then decides it.
    pub fn evaluate_tool(
        &mut self,
        request_id: u64,
        invocation_id: InvocationId,
        tool_name: String,
        args: HashMap<String, Value>,
        mode: protocol::AgentMode,
    ) {
        if self.lacks_tool(&tool_name) {
            self.core.engine.send(UiCommand::ToolEvaluationResponse {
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
        let now = self.core.clock.instant_now();
        match self.with_lua(|lua| lua.evaluate_tool_metadata(&request, now)) {
            Ok(Some(metadata)) => self.decide_tool(request, metadata),
            // A task prepares the metadata; `apply_task_outputs` decides it.
            Ok(None) => {}
            Err(error) => self.decide_tool(
                request,
                protocol::ToolMetadata {
                    preflight_error: Some(error),
                    ..Default::default()
                },
            ),
        }
    }

    fn decide_tool(&mut self, request: ToolEvaluationRequest, metadata: protocol::ToolMetadata) {
        let evaluation = self.with_lua(|lua| lua.decide_tool(&request, metadata));
        self.core.engine.send(UiCommand::ToolEvaluationResponse {
            request_id: request.request_id,
            evaluation,
        });
    }

    /// Runs a call the engine dispatched. A handler that yields finishes in a
    /// task, through [`Self::apply_task_outputs`].
    pub fn dispatch_tool(
        &mut self,
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
        tool_name: String,
        args: HashMap<String, Value>,
    ) {
        if self.lacks_tool(&tool_name) {
            let invocation =
                self.lua
                    .tool_invocation_context(&tool_name, invocation_id, request_id);
            let message = format!("tool not available in this session: {tool_name}");
            self.send_tool_result(invocation, call_id, ToolOutcome::error(message));
            return;
        }
        let mode = self.core.config.mode.clone();
        let session_id = self.conversation.id().to_owned();
        let artifact_dir = self.conversation.open().artifact_dir();
        let now = self.core.clock.instant_now();
        let (invocation, result) = self.with_lua(|lua| {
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
            self.tool_completed(invocation, call_id, outcome);
        }
    }

    /// Finishes what Lua tasks produced: tool results and evaluations.
    pub(crate) fn apply_task_outputs(&mut self, outputs: Vec<TaskDriveOutput>) {
        for output in outputs {
            match output {
                TaskDriveOutput::ToolComplete {
                    invocation,
                    call_id,
                    outcome,
                } => self.tool_completed(invocation, call_id, outcome),
                TaskDriveOutput::ToolEvaluated { request, result } => {
                    let metadata =
                        self.with_lua(|lua| lua.finish_tool_evaluation(&request, result));
                    self.decide_tool(*request, metadata);
                }
                TaskDriveOutput::NotifyError(message) => self.notify_error(message),
            }
        }
    }

    /// A tool that changes the working directory reports once the change commits.
    pub fn tool_completed(
        &mut self,
        invocation: ToolInvocationContext,
        call_id: String,
        outcome: ToolOutcome,
    ) {
        let cwd_change = match self.defer_tool_cwd_result(invocation, !outcome.is_error) {
            Ok(true) => {
                self.park_cwd_tool_completion(call_id, outcome);
                return;
            }
            Ok(false) => Ok(false),
            Err(error) => Err(error),
        };
        self.finish_lua_tool(invocation, call_id, outcome, cwd_change);
    }

    pub(super) fn finish_lua_tool(
        &mut self,
        invocation: smelt_core::lua::ToolInvocationContext,
        call_id: String,
        outcome: protocol::ToolOutcome,
        cwd_change: Result<bool, String>,
    ) {
        let protocol::ToolOutcome {
            mut content,
            mut is_error,
            mut metadata,
            display_content,
            attachments,
        } = outcome;
        match cwd_change {
            Ok(true) => {
                annotate_cwd_metadata(&mut metadata, true, None);
            }
            Ok(false) => {}
            Err(error) => {
                if !content.trim().is_empty() {
                    content = format!("{error}\n\nOriginal tool result:\n{content}");
                } else {
                    content.clone_from(&error);
                }
                is_error = true;
                annotate_cwd_metadata(&mut metadata, false, Some(&error));
            }
        }
        self.send_tool_result(
            invocation,
            call_id,
            protocol::ToolOutcome::from_parts(
                content,
                is_error,
                metadata,
                display_content,
                attachments,
            ),
        );
    }

    fn send_tool_result(
        &self,
        invocation: ToolInvocationContext,
        call_id: String,
        outcome: ToolOutcome,
    ) {
        self.core.engine.send(UiCommand::ToolResult {
            request_id: invocation.request_id,
            invocation_id: invocation.invocation_id,
            call_id,
            outcome,
        });
    }

    /// Whether the tool exists but cannot run in this session.
    fn lacks_tool(&self, name: &str) -> bool {
        self.lua.has_tool(name) && !self.lua.tool_available_for(name, self.audience())
    }
}

fn annotate_cwd_metadata(
    metadata: &mut Option<serde_json::Value>,
    committed: bool,
    error: Option<&str>,
) {
    let Some(serde_json::Value::Object(fields)) = metadata else {
        return;
    };
    fields.insert("cwd_committed".into(), serde_json::Value::Bool(committed));
    if let Some(error) = error {
        fields.insert(
            "cwd_error".into(),
            serde_json::Value::String(error.to_string()),
        );
    } else {
        fields.remove("cwd_error");
    }
}
