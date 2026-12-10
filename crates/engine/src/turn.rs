//! A turn of smelt's own model loop, run by the kernel with the frontend as
//! its tools, policy and hooks. The frontend answers over the command
//! channel, which this adapter reads while the turn runs.

use crate::agent::{build_provider, dispatch_background_cmd, next_request_id, BackgroundCtx};
use crate::host::HostCall;
use crate::tools::{ToolContext, ToolDispatcher, ToolResult};
use crate::{EngineConfig, EngineEventSender, HostCallSender};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::{
    AgentMode, Decision, EngineEvent, StartTurnPayload, ToolDef, ToolEvaluation, ToolExecutionMode,
    ToolOutcome, ToolVisibility, TurnHistory, UiCommand,
};
use smelt_kernel::{
    Control, Execution, Hooks, ModelSwitch, Policy, PreparedRequestMessages, RequestDecision,
    Services, ToolCall, Tools, Turn, Verdict,
};
use smelt_llm::{CancellationToken, FunctionSchema, ToolDefinition};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::task::Poll;
use tokio::sync::{mpsc, oneshot};

/// Runs the turn `payload` starts. Commands for the turn arrive on
/// `commands` until it ends; closing the channel cancels it. Commands are
/// routed as soon as they arrive, ahead of the turn's own progress, so the
/// turn sees them at the same points it would read them itself.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    payload: StartTurnPayload,
    config: &mut EngineConfig,
    dispatcher: &dyn ToolDispatcher,
    commands: &mut mpsc::UnboundedReceiver<UiCommand>,
    event_tx: &EngineEventSender,
    host_tx: &HostCallSender,
    client: &reqwest::Client,
    bg_cancel: &CancellationToken,
) {
    let StartTurnPayload {
        turn_id,
        input,
        mode,
        model_target,
        request_config,
        reasoning_effort,
        fast_mode,
        history,
        session_id,
        system_prompt,
        tool_visibility,
        tools,
        ..
    } = payload;
    let TurnHistory::Items(history) = history else {
        let _ = event_tx.send(EngineEvent::TurnError {
            message: "this backend needs the model history items".into(),
            kind: None,
            retry_at_ms: None,
        });
        return;
    };
    let provider = build_provider(&model_target, client, config);
    let system_prompt = system_prompt
        .or_else(|| config.system_prompt_override.clone())
        .unwrap_or_else(|| {
            smelt_kernel::build_system_prompt(
                config.system_prompt_behavior,
                smelt_kernel::SystemPromptCapabilities::from_tool_calling(provider.tool_calling()),
                config
                    .instructions
                    .as_ref()
                    .map(|instructions| instructions.text.as_str()),
                config.skill_section.as_deref(),
            )
        });
    let frontend = Frontend::new(dispatcher, event_tx, tool_visibility, tools);
    let hooks = HostHooks::new(host_tx.clone());
    let events = |event| {
        let _ = event_tx.send(event);
    };
    let clock = std::sync::Arc::clone(&config.clock);
    let (control_tx, mut controls) = mpsc::unbounded_channel();
    let turn = smelt_kernel::run(
        Turn {
            turn_id,
            session_id,
            history: history.items,
            coordinates: history.coordinates,
            input,
            system_prompt,
            mode,
            reasoning_effort,
            fast_mode,
            request_config,
            model: model_target,
        },
        Services {
            provider,
            clock: clock.as_ref(),
            tools: &frontend,
            policy: &frontend,
            hooks: &hooks,
            events: &events,
        },
        &mut controls,
    );
    tokio::pin!(turn);

    // Core tools the frontend runs through the dispatcher, such as from a
    // Lua tool that is running.
    let mut core_tools: FuturesUnordered<BoxFuture<'_, (u64, ToolResult)>> =
        FuturesUnordered::new();
    let mut commands_open = true;
    loop {
        tokio::select! {
            biased;
            command = commands.recv(), if commands_open => {
                let control = match command {
                    None => {
                        commands_open = false;
                        bg_cancel.cancel();
                        Some(Control::Cancel)
                    }
                    Some(UiCommand::ToolEvaluationResponse {
                        request_id,
                        evaluation,
                    }) => {
                        frontend.evaluations.answer(request_id, evaluation);
                        None
                    }
                    Some(UiCommand::PermissionDecision {
                        request_id,
                        approved,
                        message,
                    }) => {
                        frontend.decisions.answer(request_id, (approved, message));
                        None
                    }
                    Some(UiCommand::ToolResult {
                        request_id,
                        content,
                        is_error,
                        metadata,
                        display_content,
                        attachments,
                        ..
                    }) => {
                        let outcome = ToolOutcome::from_parts(
                            content,
                            is_error,
                            metadata,
                            display_content,
                            attachments,
                        );
                        frontend.results.answer(request_id, outcome);
                        None
                    }
                    Some(UiCommand::CallCoreTool {
                        request_id,
                        tool_name,
                        args,
                        ..
                    }) => {
                        let result = dispatcher.dispatch(&tool_name, args, &ToolContext);
                        core_tools.push(Box::pin(async move {
                            let result = match result {
                                Some(result) => result.await,
                                None => ToolResult::err(format!("tool not found: {tool_name}")),
                            };
                            (request_id, result)
                        }));
                        None
                    }
                    Some(UiCommand::Cancel) => {
                        bg_cancel.cancel();
                        Some(Control::Cancel)
                    }
                    Some(UiCommand::Steer { id, input }) => Some(Control::Steer { id, input }),
                    Some(UiCommand::Withdraw { ids }) => Some(Control::Withdraw(ids)),
                    Some(UiCommand::AppendHistoryItem { append }) => Some(Control::Append(append)),
                    Some(UiCommand::SetReasoningEffort { effort }) => {
                        Some(Control::ReasoningEffort(effort))
                    }
                    Some(UiCommand::SetFastMode { enabled }) => Some(Control::FastMode(enabled)),
                    Some(UiCommand::SetMode { mode }) => Some(Control::Mode(mode)),
                    Some(UiCommand::SetTurnModel {
                        target,
                        system_prompt,
                    }) => Some(Control::Model(Box::new(ModelSwitch {
                        provider: build_provider(&target, client, config),
                        target: *target,
                        system_prompt,
                    }))),
                    Some(UiCommand::UpdateAgentProjectContext(context)) => {
                        config.install_project_context(&context);
                        let protocol::AgentProjectContext {
                            system_prompt,
                            tools,
                            ..
                        } = *context;
                        frontend.set_host_tools(tools);
                        Some(Control::SystemPrompt(system_prompt))
                    }
                    Some(other) => {
                        let ctx = BackgroundCtx {
                            config,
                            http_client: client,
                            dispatcher,
                            event_tx,
                            host_tx,
                            bg_cancel: bg_cancel.clone(),
                        };
                        let _ = dispatch_background_cmd(other, &ctx);
                        None
                    }
                };
                if let Some(control) = control {
                    let _ = control_tx.send(control);
                }
            }
            _ = &mut turn => break,
            Some((request_id, result)) = core_tools.next(), if !core_tools.is_empty() => {
                let _ = event_tx.send(EngineEvent::CoreToolResult {
                    request_id,
                    content: result.content,
                    is_error: result.is_error,
                    metadata: result.metadata,
                });
            }
        }
        // The turn takes in each command before the next one is routed, as
        // if it read them from one queue.
        let finished =
            std::future::poll_fn(|cx| Poll::Ready(turn.as_mut().poll(cx).is_ready())).await;
        if finished {
            break;
        }
    }
}

/// The model's view of a frontend tool.
/// The tools a model request in `mode` offers: the host tools enabled in
/// `mode`, and the core tools no host tool shadows with `override_core`.
/// Turns and asks that inherit a session build it alike, so they share the
/// session's prompt cache.
pub(crate) fn tool_section(
    core_tools: Vec<ToolDefinition>,
    host_tools: &[ToolDef],
    mode: &AgentMode,
) -> Vec<ToolDefinition> {
    let mut defs = core_tools;
    defs.retain(|def| {
        !host_tools
            .iter()
            .any(|tool| tool.override_core && tool.name == def.function.name)
    });
    defs.extend(
        host_tools
            .iter()
            .filter(|tool| tool.modes.as_ref().is_none_or(|modes| modes.contains(mode)))
            .map(tool_definition),
    );
    defs
}

fn tool_definition(tool: &ToolDef) -> ToolDefinition {
    ToolDefinition::new(FunctionSchema {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters.clone(),
    })
}

/// Replies the frontend owes the turn, by request ID.
struct Replies<T>(Mutex<HashMap<u64, oneshot::Sender<T>>>);

impl<T> Replies<T> {
    fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    /// A request ID and the reply to it.
    fn expect(&self) -> (u64, oneshot::Receiver<T>) {
        let request_id = next_request_id();
        let (reply, rx) = oneshot::channel();
        let mut pending = self.0.lock().unwrap();
        // The turn no longer waits on replies whose receiver it dropped.
        pending.retain(|_, reply| !reply.is_closed());
        pending.insert(request_id, reply);
        (request_id, rx)
    }

    fn answer(&self, request_id: u64, value: T) {
        if let Some(reply) = self.0.lock().unwrap().remove(&request_id) {
            let _ = reply.send(value);
        }
    }
}

/// The frontend as the turn's tools and policy: its own tools (Lua) run on
/// the frontend, the rest on the dispatcher (MCP), and the frontend's
/// permission policy decides every call.
struct Frontend<'a> {
    dispatcher: &'a dyn ToolDispatcher,
    events: &'a EngineEventSender,
    visibility: ToolVisibility,
    host_tools: Mutex<Vec<ToolDef>>,
    evaluations: Replies<ToolEvaluation>,
    decisions: Replies<(bool, Option<String>)>,
    results: Replies<ToolOutcome>,
}

impl<'a> Frontend<'a> {
    fn new(
        dispatcher: &'a dyn ToolDispatcher,
        events: &'a EngineEventSender,
        visibility: ToolVisibility,
        host_tools: Vec<ToolDef>,
    ) -> Self {
        let frontend = Self {
            dispatcher,
            events,
            visibility,
            host_tools: Mutex::new(Vec::new()),
            evaluations: Replies::new(),
            decisions: Replies::new(),
            results: Replies::new(),
        };
        frontend.set_host_tools(host_tools);
        frontend
    }

    fn set_host_tools(&self, tools: Vec<ToolDef>) {
        *self.host_tools.lock().unwrap() = tools
            .into_iter()
            .filter(|tool| self.visibility.includes(tool.headless))
            .collect();
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }

    /// How the frontend runs tool `name`, when it runs it: a frontend tool
    /// shadows a dispatcher tool of the same name only with `override_core`.
    fn host_execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.host_tools
            .lock()
            .unwrap()
            .iter()
            .find(|tool| {
                tool.name == name && (tool.override_core || !self.dispatcher.contains(name))
            })
            .map(|tool| tool.execution_mode)
    }
}

impl Tools for Frontend<'_> {
    fn definitions(&self, mode: &AgentMode) -> Vec<ToolDefinition> {
        tool_section(
            self.dispatcher.definitions(),
            &self.host_tools.lock().unwrap(),
            mode,
        )
    }

    fn execution(&self, name: &str) -> Option<Execution> {
        match self.host_execution(name) {
            Some(ToolExecutionMode::Sequential) => Some(Execution::Sequential),
            Some(_) => Some(Execution::Concurrent),
            None => self
                .dispatcher
                .contains(name)
                .then_some(Execution::Concurrent),
        }
    }

    fn call<'c>(&'c self, call: &'c ToolCall) -> BoxFuture<'c, ToolOutcome> {
        if self.host_execution(&call.name).is_some() {
            let (request_id, result) = self.results.expect();
            self.emit(EngineEvent::ToolDispatch {
                request_id,
                invocation_id: call.invocation_id,
                call_id: call.call_id.clone(),
                tool_name: call.name.clone(),
                args: call.args.clone(),
            });
            return Box::pin(async move {
                result
                    .await
                    .unwrap_or_else(|_| ToolOutcome::new("cancelled".into(), true, None))
            });
        }
        let result = self
            .dispatcher
            .dispatch(&call.name, call.args.clone(), &ToolContext);
        Box::pin(async move {
            let result = match result {
                Some(result) => result.await,
                None => ToolResult::err("Tool is no longer available"),
            };
            ToolOutcome::from_parts(
                result.content,
                result.is_error,
                result.metadata,
                Vec::new(),
                result.attachments,
            )
        })
    }

    fn begin_turn(&self, turn_id: u64) {
        self.dispatcher.begin_turn(turn_id);
    }

    fn end_turn(&self, turn_id: u64) {
        self.dispatcher.end_turn(turn_id);
    }
}

impl Policy for Frontend<'_> {
    fn check<'c>(&'c self, call: &'c ToolCall) -> BoxFuture<'c, Verdict> {
        let (request_id, evaluation) = self.evaluations.expect();
        self.emit(EngineEvent::ToolEvaluationRequest {
            request_id,
            invocation_id: call.invocation_id,
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            args: call.args.clone(),
            mode: call.mode.clone(),
        });
        Box::pin(async move {
            let ToolEvaluation { decision, metadata } =
                evaluation.await.unwrap_or_else(|_| ToolEvaluation::deny());
            match decision {
                Decision::Allow => Verdict::Allow { message: None },
                Decision::Ask => {
                    let (request_id, decision) = self.decisions.expect();
                    self.emit(EngineEvent::RequestPermission {
                        request_id,
                        invocation_id: call.invocation_id,
                        call_id: call.call_id.clone(),
                        tool_name: call.name.clone(),
                        provider: None,
                        native: None,
                        args: call.args.clone(),
                        called_at_ms: call.called_at_ms,
                        summary: metadata.summary,
                        access: metadata.access,
                    });
                    match decision.await.unwrap_or((false, None)) {
                        (true, message) => Verdict::Allow { message },
                        (false, message) => Verdict::Decline {
                            outcome: denial_outcome(message),
                        },
                    }
                }
                Decision::Deny => Verdict::Block {
                    outcome: ToolOutcome::new(
                        "The user's permission settings blocked this tool call. \
                         Try a different approach or ask the user for guidance."
                            .to_string(),
                        false,
                        None,
                    ),
                    summary: metadata.summary,
                },
                Decision::Error(error) => Verdict::Block {
                    outcome: ToolOutcome::new(error, true, None),
                    summary: metadata.summary,
                },
            }
        })
    }
}

fn denial_outcome(message: Option<String>) -> ToolOutcome {
    let denial = match message {
        Some(message) => format!("The user denied this tool call with message: {message}"),
        None => "The user denied this tool call. Try a different \
                 approach or ask the user for guidance."
            .to_string(),
    };
    ToolOutcome::new(denial, false, None)
}

/// The frontend's hooks, which it answers through host callbacks. A
/// frontend that services no callbacks, or drops one, changes nothing.
pub(crate) struct HostHooks {
    host: HostCallSender,
}

impl HostHooks {
    pub(crate) fn new(host: HostCallSender) -> Self {
        Self { host }
    }

    fn call<T: Send + 'static>(
        &self,
        call: impl FnOnce(oneshot::Sender<T>) -> HostCall,
        fallback: T,
    ) -> BoxFuture<'static, T> {
        let (reply, rx) = oneshot::channel();
        if self.host.send(call(reply)).is_err() {
            return Box::pin(std::future::ready(fallback));
        }
        Box::pin(async move { rx.await.unwrap_or(fallback) })
    }
}

impl Hooks for HostHooks {
    fn prepare_request<'a>(
        &'a self,
        turn_id: u64,
        messages: PreparedRequestMessages,
        estimated_tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        self.call(
            |reply| HostCall::PrepareRequest {
                turn_id,
                messages,
                estimated_tokens,
                reply,
            },
            RequestDecision::Continue,
        )
    }

    fn on_response<'a>(
        &'a self,
        turn_id: u64,
        message: protocol::Message,
    ) -> BoxFuture<'a, Option<protocol::Message>> {
        self.call(
            |reply| HostCall::ProviderResponse {
                turn_id,
                message,
                reply,
            },
            None,
        )
    }

    fn recover_context_limit<'a>(
        &'a self,
        turn_id: u64,
        messages: Vec<protocol::Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        self.call(
            |reply| HostCall::RecoverFromContextLimit {
                turn_id,
                messages,
                reply,
            },
            RequestDecision::Continue,
        )
    }

    fn audit(
        &self,
        session_id: &str,
        entry: protocol::request_log::RequestLogEntry,
        payload: protocol::request_log::RequestAuditPayloadMode,
    ) {
        let _ = self.host.send(HostCall::RequestAudit {
            session_id: session_id.to_owned(),
            entry: Box::new(entry),
            payload_mode: payload,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_section_holds_host_tools_of_the_mode_and_unshadowed_core_tools() {
        let host_tool = |name: &str, modes: Option<Vec<AgentMode>>, override_core: bool| ToolDef {
            name: name.into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            modes,
            execution_mode: ToolExecutionMode::Concurrent,
            override_core,
            headless: true,
            claude_code: None,
        };
        let core_tool = |name: &str| {
            ToolDefinition::new(FunctionSchema {
                name: name.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            })
        };
        let write = AgentMode::parse("write").unwrap();
        let host_tools = [
            host_tool("present_plan", Some(vec![AgentMode::plan()]), false),
            host_tool("edit_file", Some(vec![write.clone()]), false),
            host_tool("bash", None, true),
            host_tool("read_file", None, false),
        ];

        let names = |mode: &AgentMode| -> Vec<String> {
            let mut names: Vec<String> = tool_section(
                vec![core_tool("mcp_search"), core_tool("bash")],
                &host_tools,
                mode,
            )
            .into_iter()
            .map(|def| def.function.name)
            .collect();
            names.sort();
            names
        };

        assert_eq!(
            names(&write),
            ["bash", "edit_file", "mcp_search", "read_file"]
        );
        assert_eq!(
            names(&AgentMode::plan()),
            ["bash", "mcp_search", "present_plan", "read_file"]
        );
    }
}
