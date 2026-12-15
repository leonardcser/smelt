//! A turn of smelt's own model loop, run by the kernel with the frontend as
//! its tools, policy and hooks. The frontend answers over the command
//! channel, which this adapter reads while the turn runs.

use crate::agent::{dispatch_background_cmd, next_request_id, provider_client, BackgroundCtx};
use crate::host::{HostCall, RequestReply};
use crate::{EngineConfig, EngineEventSender, HostCallSender};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::{
    AgentMode, Decision, EngineEvent, ModelHistoryCoordinates, StartTurnPayload, ToolDef,
    ToolEvaluation, ToolExecutionMode, ToolOutcome, ToolVisibility, TurnEvent, TurnHistory,
    UiCommand,
};
use smelt_kernel::{
    Control, Hooks, Policy, PreparedRequestMessages, RequestAttempt, RequestDecision, Services,
    ToolCall, Tools, Turn, TurnSettings, Verdict,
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
    core_tools: &dyn Tools,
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
        let _ = event_tx.send(EngineEvent::Turn(protocol::TurnEvent::TurnError {
            message: "this backend needs the model history items".into(),
            kind: None,
            retry_at_ms: None,
        }));
        return;
    };
    let frontend = Frontend::new(core_tools, event_tx, tool_visibility, tools, mode);
    let hooks =
        HostHooks::new(host_tx.clone(), request_config.request_audit).at(history.coordinates);
    let events = |event: protocol::TurnEvent| {
        let _ = event_tx.send(hooks.in_session(event).into());
    };
    let clock = std::sync::Arc::clone(&config.clock);
    let (control_tx, mut controls) = mpsc::unbounded_channel();
    let turn = smelt_kernel::run(
        Turn {
            turn_id,
            history: history.items,
            ..Turn::new(
                TurnSettings {
                    system_prompt,
                    reasoning_effort,
                    fast_mode,
                    cache_ttl_long: request_config.cache_ttl_long,
                    session_id: session_id.clone(),
                    ..TurnSettings::new(model_target)
                },
                input,
            )
        },
        Services {
            client: provider_client(client, config),
            clock: clock.as_ref(),
            tools: &frontend,
            policy: &frontend,
            hooks: &hooks,
            events: &events,
        },
        &mut controls,
    );
    tokio::pin!(turn);

    // Core tools the frontend runs through the core_tools, such as from a
    // Lua tool that is running.
    let mut nested_calls: FuturesUnordered<BoxFuture<'_, (u64, ToolOutcome)>> =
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
                        parent_invocation_id,
                        parent_call_id,
                        tool_name,
                        args,
                    }) => {
                        let call = crate::nested_call(
                            parent_invocation_id,
                            parent_call_id,
                            tool_name,
                            args,
                            smelt_kernel::TurnContext::new(session_id.as_str(), turn_id, bg_cancel.child_token()),
                        );
                        nested_calls.push(Box::pin(async move {
                            (request_id, crate::run_core_tool(core_tools, call).await)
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
                    Some(UiCommand::SetMode { mode }) => {
                        *frontend.mode.lock().unwrap() = mode;
                        None
                    }
                    Some(UiCommand::SetTurnModel {
                        target,
                        system_prompt,
                    }) => Some(Control::Model {
                        target,
                        system_prompt,
                    }),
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
                            core_tools,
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
            Some((request_id, outcome)) = nested_calls.next(), if !nested_calls.is_empty() => {
                let _ = event_tx.send(EngineEvent::CoreToolResult {
                    request_id,
                    content: outcome.content,
                    is_error: outcome.is_error,
                    metadata: outcome.metadata,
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
/// the frontend, the rest on the core_tools (MCP), and the frontend's
/// permission policy decides every call.
struct Frontend<'a> {
    core_tools: &'a dyn Tools,
    events: &'a EngineEventSender,
    visibility: ToolVisibility,
    host_tools: Mutex<Vec<ToolDef>>,
    /// The mode the frontend is in: it picks the frontend tools the model
    /// sees and travels with each call the frontend evaluates.
    mode: Mutex<AgentMode>,
    evaluations: Replies<ToolEvaluation>,
    decisions: Replies<(bool, Option<String>)>,
    results: Replies<ToolOutcome>,
    /// What the user said with an approval, by the call it approved.
    approval_messages: Mutex<HashMap<protocol::InvocationId, String>>,
}

impl<'a> Frontend<'a> {
    fn new(
        core_tools: &'a dyn Tools,
        events: &'a EngineEventSender,
        visibility: ToolVisibility,
        host_tools: Vec<ToolDef>,
        mode: AgentMode,
    ) -> Self {
        let frontend = Self {
            core_tools,
            events,
            visibility,
            host_tools: Mutex::new(Vec::new()),
            mode: Mutex::new(mode),
            evaluations: Replies::new(),
            decisions: Replies::new(),
            results: Replies::new(),
            approval_messages: Mutex::new(HashMap::new()),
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
    /// shadows a core_tools tool of the same name only with `override_core`.
    fn host_execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.host_tools
            .lock()
            .unwrap()
            .iter()
            .find(|tool| {
                tool.name == name
                    && (tool.override_core || self.core_tools.execution(name).is_none())
            })
            .map(|tool| tool.execution_mode)
    }
}

impl Tools for Frontend<'_> {
    fn definitions(&self) -> Vec<ToolDefinition> {
        tool_section(
            self.core_tools.definitions(),
            &self.host_tools.lock().unwrap(),
            &self.mode.lock().unwrap(),
        )
    }

    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.host_execution(name)
            .or_else(|| self.core_tools.execution(name))
    }

    fn is_terminal(&self, name: &str) -> bool {
        self.host_execution(name).is_none() && self.core_tools.is_terminal(name)
    }

    /// Runs `call`. A message the user gave with its approval reaches the
    /// model with the result.
    fn call<'c>(&'c self, call: &'c ToolCall) -> BoxFuture<'c, smelt_kernel::ToolResult> {
        let message = self
            .approval_messages
            .lock()
            .unwrap()
            .remove(&call.invocation_id);
        let run = if self.host_execution(&call.name).is_some() {
            let (request_id, result) = self.results.expect();
            self.emit(EngineEvent::ToolDispatch {
                request_id,
                invocation_id: call.invocation_id,
                call_id: call.call_id.clone(),
                tool_name: call.name.clone(),
                args: call.args.clone(),
            });
            Box::pin(async move {
                result
                    .await
                    .unwrap_or_else(|_| ToolOutcome::new("cancelled".into(), true, None))
                    .into()
            })
        } else {
            self.core_tools.call(call)
        };
        let Some(message) = message else { return run };
        if self.is_terminal(&call.name) {
            return run;
        }
        Box::pin(async move {
            let mut outcome = run.await.into_outcome();
            outcome
                .content
                .push_str(&format!("\n\nUser message: {message}"));
            outcome.into()
        })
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
            mode: self.mode.lock().unwrap().clone(),
        });
        Box::pin(async move {
            let ToolEvaluation { decision, metadata } =
                evaluation.await.unwrap_or_else(|_| ToolEvaluation::deny());
            match decision {
                Decision::Allow => Verdict::Allow,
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
                        (true, message) => {
                            if let Some(message) = message {
                                self.approval_messages
                                    .lock()
                                    .unwrap()
                                    .insert(call.invocation_id, message);
                            }
                            Verdict::Allow
                        }
                        (false, message) => Verdict::Deny(denial_outcome(message)),
                    }
                }
                Decision::Deny => Verdict::Deny(ToolOutcome::new(
                    "The user's permission settings blocked this tool call. \
                     Try a different approach or ask the user for guidance."
                        .to_string(),
                    false,
                    None,
                )),
                Decision::Error(error) => Verdict::Deny(ToolOutcome::new(error, true, None)),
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
    audit: protocol::RequestAuditMode,
    /// Where the turn's history sits in the session's history. A host's
    /// replacement moves it.
    coordinates: Mutex<ModelHistoryCoordinates>,
}

impl HostHooks {
    /// Hooks that ask the host, and hand it request audits as `audit` says.
    pub(crate) fn new(host: HostCallSender, audit: protocol::RequestAuditMode) -> Self {
        Self {
            host,
            audit,
            coordinates: Mutex::new(ModelHistoryCoordinates::canonical()),
        }
    }

    /// These hooks for a turn whose history sits in the session at `coordinates`.
    pub(crate) fn at(self, coordinates: ModelHistoryCoordinates) -> Self {
        *self.coordinates.lock().unwrap() = coordinates;
        self
    }

    /// `event` with its history indexed in the session's history rather
    /// than the turn's.
    pub(crate) fn in_session(&self, event: TurnEvent) -> TurnEvent {
        let coordinates = *self.coordinates.lock().unwrap();
        match event {
            TurnEvent::HistoryAppended { turn_id, delta } => TurnEvent::HistoryAppended {
                turn_id,
                delta: coordinates.canonical_delta(delta),
            },
            TurnEvent::HistoryUpdated { turn_id, update } => TurnEvent::HistoryUpdated {
                turn_id,
                update: coordinates.canonical_delta(update),
            },
            TurnEvent::Steered {
                turn_id,
                ids,
                delta,
            } => TurnEvent::Steered {
                turn_id,
                ids,
                delta: coordinates.canonical_delta(delta),
            },
            TurnEvent::TurnComplete {
                turn_id,
                history,
                meta,
            } => TurnEvent::TurnComplete {
                turn_id,
                history: history.map(|delta| coordinates.canonical_delta(delta)),
                meta,
            },
            event => event,
        }
    }

    /// The decision of the host's `reply`. A replacement the turn takes
    /// moves the turn's history to where the host says it sits.
    fn decide(&self, reply: RequestReply) -> RequestDecision {
        let replaced = match &reply.decision {
            RequestDecision::Replace(messages) => !messages.is_empty(),
            RequestDecision::ReplaceHistory(history) => !history.is_empty(),
            _ => false,
        };
        if replaced {
            *self.coordinates.lock().unwrap() = reply.coordinates;
        }
        reply.decision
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
    fn on_tool_results(
        &self,
        _: smelt_kernel::TurnContext,
        invocations: &mut [protocol::ToolInvocation],
        history: &[protocol::HistoryItem],
    ) {
        smelt_kernel::dedup_tool_results(invocations, history);
    }

    fn prepare_request<'a>(
        &'a self,
        context: smelt_kernel::TurnContext,
        messages: PreparedRequestMessages,
        estimated_tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        let reply = self.call(
            |reply| HostCall::PrepareRequest {
                turn_id: context.turn_id,
                messages,
                estimated_tokens,
                reply,
            },
            RequestDecision::Continue.into(),
        );
        Box::pin(async move { self.decide(reply.await) })
    }

    fn on_response<'a>(
        &'a self,
        context: smelt_kernel::TurnContext,
        message: protocol::Message,
    ) -> BoxFuture<'a, Option<protocol::Message>> {
        self.call(
            |reply| HostCall::ProviderResponse {
                turn_id: context.turn_id,
                message,
                reply,
            },
            None,
        )
    }

    fn recover_context_limit<'a>(
        &'a self,
        context: smelt_kernel::TurnContext,
        messages: Vec<protocol::Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        let reply = self.call(
            |reply| HostCall::RecoverFromContextLimit {
                turn_id: context.turn_id,
                messages,
                reply,
            },
            RequestDecision::Continue.into(),
        );
        Box::pin(async move { self.decide(reply.await) })
    }

    fn on_request_attempt(&self, attempt: &RequestAttempt<'_>) {
        if let Some((entry, payload_mode)) = crate::request_log::entry(attempt, self.audit) {
            let _ = self.host.send(HostCall::RequestAudit {
                session_id: attempt.session_id.to_owned(),
                entry: Box::new(entry),
                payload_mode,
            });
        }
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
