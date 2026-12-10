//! The calls the agent asks smelt about: permission requests for its own
//! tools, which smelt's policy and the user decide, and calls of smelt's
//! tools through smelt's MCP server.

use super::{agent, http, tools, Runtime, MAX_PENDING};
use crate::native::tools::{Call, Next};
use crate::native::{Failure, NativeToolCall};
use agent_client_protocol_schema::v1 as acp;
use protocol::{Decision, EngineEvent, ToolEvaluation};
use serde_json::{json, Value};
use smelt_provider::AgentKind;
use std::collections::HashMap;
use tokio::sync::oneshot;

/// A permission request of the agent, while smelt decides it.
pub(super) struct Gate {
    policy_revision: u64,
    /// The JSON-RPC ID of the agent's request.
    request: Value,
    call_id: String,
    call: tools::Call,
    options: Vec<acp::PermissionOption>,
}

/// Where the result of a smelt tool the agent called through smelt's MCP
/// server goes: the MCP request `id`, answered over `sender`.
pub(super) struct McpReply {
    id: Value,
    sender: oneshot::Sender<Option<Value>>,
}

type SmeltCall = Call<McpReply>;

impl Runtime<'_> {
    /// The user decided request `request_id`, about a permission request of
    /// the agent or a call of a smelt tool.
    pub(super) async fn decided(
        &mut self,
        request_id: u64,
        approved: bool,
        message: Option<String>,
    ) -> Result<(), Failure> {
        let revision = self.policy_revision;
        if let Some(gate) = self.approvals.remove(&request_id) {
            let approved = approved && gate.policy_revision == revision;
            return self.permission_reply(gate, Some(approved)).await;
        }
        let message = message
            .as_deref()
            .unwrap_or("Permission denied by the user");
        let next = self
            .smelt_tools
            .decided(request_id, approved, message, |call| {
                call.policy_revision != revision
            });
        self.smelt_tool(next);
        Ok(())
    }

    /// smelt's policy judged a call of a smelt tool.
    pub(super) fn evaluated(&mut self, request_id: u64, evaluation: ToolEvaluation) {
        let revision = self.policy_revision;
        let next = self.smelt_tools.evaluated(request_id, evaluation, |call| {
            call.policy_revision != revision
        });
        self.smelt_tool(next);
    }

    pub(super) fn permission_request(
        &mut self,
        request: Value,
        permission: acp::RequestPermissionRequest,
        now_ms: u64,
    ) {
        let fields = permission.tool_call.fields.clone();
        let call_id = permission.tool_call.tool_call_id.0.to_string();
        self.transcript.update(
            acp::SessionUpdate::ToolCallUpdate(permission.tool_call),
            now_ms,
        );
        let call = self
            .transcript
            .call(&call_id)
            .cloned()
            .unwrap_or_else(|| tools::Call::from_update(&fields));
        let gate = Gate {
            policy_revision: self.policy_revision,
            request,
            call_id,
            call,
            options: permission.options,
        };
        if self.pending() >= MAX_PENDING {
            self.gates
                .push(Box::pin(async move { (gate, ToolEvaluation::deny()) }));
            return;
        }
        let (checked_as, access) = gate.call.policy();
        let call = NativeToolCall {
            provider: self.name().to_owned(),
            agent: AgentKind::Acp,
            tool: gate.call.name().into(),
            args: gate.call.args(),
            checked_as,
            access,
        };
        let evaluation =
            crate::native::evaluate(self.session.host, &self.payload, self.mode.clone(), call);
        self.gates
            .push(Box::pin(async move { (gate, evaluation.await) }));
    }

    fn pending(&self) -> usize {
        self.gates.len() + self.approvals.len() + self.smelt_tools.pending()
    }

    pub(super) async fn gated(
        &mut self,
        gate: Gate,
        evaluation: ToolEvaluation,
    ) -> Result<(), Failure> {
        if gate.policy_revision != self.policy_revision {
            return self.permission_reply(gate, Some(false)).await;
        }
        match evaluation.decision {
            Decision::Allow => self.permission_reply(gate, Some(true)).await,
            Decision::Ask => {
                let now_ms = self.now_ms();
                let invocation_id =
                    self.transcript
                        .invocation(&gate.call_id, || gate.call.clone(), now_ms);
                let id = agent::next_request_id();
                self.request_approval(
                    id,
                    invocation_id,
                    &gate.call_id,
                    gate.call.name(),
                    gate.call.args(),
                    true,
                    evaluation.metadata,
                );
                self.approvals.insert(id, gate);
                Ok(())
            }
            Decision::Deny | Decision::Error(_) => self.permission_reply(gate, Some(false)).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn request_approval(
        &self,
        id: u64,
        invocation_id: protocol::InvocationId,
        call_id: &str,
        tool_name: &str,
        args: HashMap<String, Value>,
        native: bool,
        metadata: protocol::ToolMetadata,
    ) {
        let _ = self.session_tx().send(EngineEvent::RequestPermission {
            request_id: id,
            invocation_id,
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            provider: native.then(|| self.name().to_owned()),
            native: native.then(|| protocol::NativeTool {
                origin: AgentKind::Acp.as_config_str().into(),
                name: tool_name.into(),
            }),
            args,
            called_at_ms: self.now_ms(),
            summary: metadata.summary,
            access: metadata.access,
        });
    }

    /// Answers a permission request: `Some(true)` allows the call once,
    /// `Some(false)` rejects it once, and `None` reports the turn cancelled.
    pub(super) async fn permission_reply(
        &mut self,
        gate: Gate,
        approved: Option<bool>,
    ) -> Result<(), Failure> {
        let Some(agent) = &mut self.agent else {
            return Ok(());
        };
        let pick = |kinds: &[acp::PermissionOptionKind]| {
            kinds.iter().find_map(|kind| {
                gate.options
                    .iter()
                    .find(|option| option.kind == *kind)
                    .map(|option| option.option_id.0.to_string())
            })
        };
        let option = match approved {
            Some(true) => pick(&[
                acp::PermissionOptionKind::AllowOnce,
                acp::PermissionOptionKind::AllowAlways,
            ]),
            Some(false) => pick(&[
                acp::PermissionOptionKind::RejectOnce,
                acp::PermissionOptionKind::RejectAlways,
            ]),
            None => None,
        };
        let outcome = match option {
            Some(option) => json!({"outcome": "selected", "optionId": option}),
            None => json!({"outcome": "cancelled"}),
        };
        agent
            .rpc
            .respond(&gate.request, json!({ "outcome": outcome }))
            .await?;
        Ok(())
    }

    /// smelt tools the agent sees through smelt's MCP server.
    pub(super) fn tool_list(&self) -> Vec<Value> {
        crate::native::mcp::tool_list(
            self.payload.tools.iter().filter(|tool| {
                self.payload.tool_visibility.includes(tool.headless)
                    && tool
                        .modes
                        .as_ref()
                        .is_none_or(|modes| modes.contains(&self.mode))
            }),
            &self.payload.tools,
            self.session.dispatcher,
        )
    }

    pub(super) fn mcp_message(&mut self, message: http::Message) {
        let http::Message { message, reply } = message;
        let (id, name, args) = match crate::native::mcp::request(&message, || self.tool_list()) {
            crate::native::mcp::Request::Notification => {
                let _ = reply.send(None);
                return;
            }
            crate::native::mcp::Request::Reply(response) => {
                let _ = reply.send(Some(response));
                return;
            }
            crate::native::mcp::Request::Call { id, name, args } => (id, name, args),
        };
        let listed = self
            .tool_list()
            .iter()
            .any(|tool| tool["name"].as_str() == Some(name.as_str()));
        if !listed || self.pending() >= MAX_PENDING {
            let result =
                protocol::ToolOutcome::new("Tool is unavailable in this mode".into(), true, None);
            let _ = reply.send(Some(crate::native::mcp::tool_result(&id, &result)));
            return;
        }
        let call = SmeltCall {
            policy_revision: self.policy_revision,
            call_id: format!("smelt-{}", agent::next_request_id()),
            invocation_id: crate::agent::next_invocation_id(),
            tool_name: name,
            args,
            reply: McpReply { id, sender: reply },
        };
        self.smelt_tools
            .evaluate(&self.session_tx(), self.mode.clone(), call);
    }

    /// Takes a smelt tool call of the agent to its next step.
    pub(super) fn smelt_tool(&mut self, next: Option<Next<McpReply>>) {
        match next {
            Some(Next::Run(call)) => self.smelt_tools.run(
                call,
                &self.session_tx(),
                &self.payload.tools,
                self.session.dispatcher,
            ),
            Some(Next::Ask(id, call, metadata)) => {
                self.request_approval(
                    id,
                    call.invocation_id,
                    &call.call_id,
                    &call.tool_name,
                    call.args.clone(),
                    false,
                    metadata,
                );
                self.smelt_tools.ask(id, call);
            }
            Some(Next::Reply(call, outcome)) => self.tool_reply(call, outcome),
            None => {}
        }
    }

    pub(super) fn tool_reply(&mut self, call: SmeltCall, result: protocol::ToolOutcome) {
        let McpReply { id, sender } = call.reply;
        let _ = sender.send(Some(crate::native::mcp::tool_result(&id, &result)));
    }
}
