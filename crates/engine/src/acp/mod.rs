//! A host for coding agents that speak the Agent Client Protocol
//! (<https://agentclientprotocol.com>), such as Google's Antigravity CLI.
//!
//! smelt is the ACP client: it starts the agent, opens a session in the
//! workspace, and sends each turn as a prompt. The agent runs its own loop,
//! tools, models and login. smelt shows its updates, decides the tool calls it
//! asks permission for with smelt's policy, and offers smelt's own tools
//! through an MCP server when the agent accepts one over HTTP. Only the
//! standard protocol is used, so any ACP agent works the same way.

mod ask;
mod calls;
mod connect;
mod http;
mod models;
mod options;
mod rpc;
pub mod schema;
mod session;
#[cfg(all(test, unix))]
mod tests;
mod tools;
mod transcript;

pub(crate) use ask::ask;
pub use models::cached as cached_models;

use crate::native::tools::{Finished, SmeltTools};
use crate::native::Session;
use crate::native::{
    emit_complete, emit_error, emit_failure, history_items, imported_history, input_history,
    is_continuation, until, Failure, CONTINUE_PROMPT,
};
use crate::{agent, EngineEventSender};
use calls::{Gate, McpReply};
use connect::{Connection, Launch, SETUP_TIMEOUT};
use futures_util::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use protocol::{
    AgentCommand, Content, EngineEvent, HistoryItem, StartTurnInput, StartTurnPayload, SteerId,
    ToolEvaluation, UiCommand,
};
use rpc::Rpc;
use schema as acp;
use serde_json::{json, Value};
use smelt_jsonrpc::{Incoming, RpcError};
use smelt_llm::AgentKind;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use transcript::Transcript;

/// How long an agent may take to change a session setting.
const SETTING_TIMEOUT: Duration = Duration::from_secs(30);
/// Most permission requests and tool calls a session may leave waiting.
const MAX_PENDING: usize = 256;

/// Input for the agent that waits for its answer to end, as ACP takes one
/// prompt at a time: a steer of the host, which it may withdraw, or a note.
struct Followup {
    steer: Option<SteerId>,
    input: StartTurnInput,
}

/// A smelt turn: one prompt, then the follow-ups sent while it ran.
struct Turn {
    id: u64,
    started: std::time::Instant,
}

/// One agent process and the ACP session it holds.
struct Agent {
    rpc: Rpc,
    session_id: String,
    capabilities: acp::AgentCapabilities,
    options: options::Options,
    /// smelt's MCP server, which serves the agent while it is kept.
    _mcp: Option<http::Server>,
    mcp_messages: Option<mpsc::Receiver<http::Message>>,
    launch: Launch,
    /// The running `session/prompt` request.
    prompt: Option<u64>,
    /// smelt cancelled the prompt and waits for the agent to end it. Its
    /// updates meanwhile belong to the cancelled turn.
    cancelling: bool,
}

struct Runtime<'a> {
    session: Session<'a>,
    payload: StartTurnPayload,
    agent: Option<Agent>,
    mode: protocol::AgentMode,
    /// Bumped when the mode or workspace changes, which voids pending decisions.
    policy_revision: u64,
    turn: Option<Turn>,
    /// The conversation the agent's session holds.
    history: protocol::HistoryIdentity,
    transcript: Transcript,
    followups: Vec<Followup>,
    gates: FuturesUnordered<BoxFuture<'static, (Gate, ToolEvaluation)>>,
    /// The agent's permission requests the user decides, by request ID.
    approvals: HashMap<u64, Gate>,
    /// Calls of smelt tools the user decides, by request ID.
    smelt_tools: SmeltTools<'a, McpReply>,
}

pub(crate) async fn run_session(session: Session<'_>, payload: StartTurnPayload) {
    let mut runtime = Runtime {
        transcript: Transcript::new(
            session.tx.clone(),
            payload.model_target.provider.clone(),
            payload.turn_id,
        ),
        mode: payload.mode.clone(),
        payload,
        session,
        agent: None,
        policy_revision: 0,
        turn: None,
        history: protocol::HistoryIdentity::default(),
        followups: Vec::new(),
        gates: FuturesUnordered::new(),
        approvals: HashMap::new(),
        smelt_tools: SmeltTools::new(),
    };
    let result = match runtime.open().await {
        Ok(()) => runtime.drive().await,
        Err(failure) => Err(failure),
    };
    runtime.end(result).await;
}

impl Runtime<'_> {
    fn session_tx(&self) -> EngineEventSender {
        self.session.session_tx()
    }

    fn live_tx(&self) -> EngineEventSender {
        self.session.live_tx(self.turn.is_some())
    }

    fn name(&self) -> &str {
        &self.payload.model_target.provider
    }

    fn now_ms(&self) -> u64 {
        protocol::clock::unix_time_ms(self.session.config.clock.as_ref())
    }

    fn working(&self) -> bool {
        self.turn.is_some()
            || self
                .agent
                .as_ref()
                .is_some_and(|agent| agent.prompt.is_some())
    }

    fn report(&mut self) {
        if self.agent.is_none() {
            return;
        }
        let working = self.working();
        self.session.report(working);
    }

    fn agent_command(&self) -> Result<AgentCommand, Failure> {
        self.payload.model_target.agent.clone().ok_or_else(|| {
            Failure::from(format!(
                "provider {} of type \"acp\" needs a command to start its agent",
                self.name()
            ))
        })
    }

    /// Opens the turn in `self.payload`: on the running session while it
    /// holds the payload's conversation and launch settings, otherwise on a
    /// new process that resumes or imports it.
    async fn open(&mut self) -> Result<(), Failure> {
        self.turn = Some(Turn {
            id: self.payload.turn_id,
            started: self.session.config.clock.instant_now(),
        });
        let protocol::TurnHistory::Identity(history) = std::mem::take(&mut self.payload.history)
        else {
            return Err("ACP agents need the history identity".into());
        };
        let launch = Launch {
            agent: self.agent_command()?,
            cwd: self.session.config.cwd.clone(),
            ephemeral: self.payload.ephemeral,
            smelt_tools: self.payload.model_target.config.tool_calling().then(|| {
                self.tool_list()
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect()
            }),
        };
        self.absorb_committed();
        self.await_cancelled().await?;
        let reuse = self
            .agent
            .as_ref()
            .is_some_and(|agent| agent.launch == launch)
            && history.key() == self.history.key();
        if !reuse {
            self.retire(None).await;
        }
        let mut content = prompt_content(&self.payload.input)?;
        if !reuse {
            let imported = self.start(&history, launch).await?;
            if let Some(text) = imported {
                content.insert(0, json!({"type":"text", "text":text}));
            }
        }
        self.history = history.clone();
        self.transcript
            .retarget(self.session.tx.clone(), self.payload.turn_id, history.len);
        self.apply_settings().await?;
        if !is_continuation(&self.payload.input) {
            self.transcript.append(input_history(&self.payload.input));
        }
        self.prompt(content).await?;
        Ok(())
    }

    /// Starts the agent and opens a session holding `history`: the linked
    /// session when the agent can resume it, or a new one. Returns the
    /// conversation to import into a new session's first prompt.
    async fn start(
        &mut self,
        history: &protocol::HistoryIdentity,
        launch: Launch,
    ) -> Result<Option<String>, Failure> {
        let mut connection = Connection::open(
            self.name(),
            &launch.agent,
            &launch.cwd,
            &self.payload.control_env,
            self.session.config.agent_launcher.as_deref(),
        )
        .await?;
        let capabilities = connection.capabilities.clone();
        let mut mcp = None;
        let mut mcp_messages = None;
        let mut mcp_servers = Vec::new();
        if launch.smelt_tools.is_some() && capabilities.mcp_capabilities.http {
            let (server, messages) = http::Server::start().await?;
            mcp_servers.push(json!({
                "type": "http",
                "name": crate::native::mcp::SERVER_NAME,
                "url": server.url,
                "headers": [{"name": "Authorization", "value": format!("Bearer {}", server.token)}],
            }));
            mcp = Some(server);
            mcp_messages = Some(messages);
        }
        let mut setup = json!({"cwd": launch.cwd, "mcpServers": mcp_servers});
        if let Some(prompt) = self.system_prompt(&capabilities) {
            setup["systemPrompt"] = prompt;
        }
        let linked = (!self.payload.ephemeral)
            .then(|| {
                session::load(
                    &self.payload.artifact_dir,
                    &launch.agent,
                    &launch.cwd,
                    history,
                )
            })
            .flatten();
        let mut opened = None;
        if let Some(session_id) = linked {
            let method = if capabilities.session_capabilities.resume {
                Some("session/resume")
            } else if capabilities.load_session {
                Some("session/load")
            } else {
                None
            };
            if let Some(method) = method {
                let mut params = setup.clone();
                params["sessionId"] = json!(session_id);
                // A loaded session replays its conversation, which smelt has.
                if let Ok(response) = connection
                    .rpc
                    .call(method, params, SETUP_TIMEOUT, |_, _| {})
                    .await?
                {
                    opened = Some((session_id, response));
                }
            }
        }
        let imported = match opened {
            Some(_) => None,
            None if history.is_empty() => None,
            None => {
                let items = history_items(self.session.host, self.payload.turn_id, history).await?;
                Some(imported_history(&items))
            }
        };
        let (session_id, response) = match opened {
            Some(opened) => opened,
            None => connection.new_session(setup).await?,
        };
        let options = options::Options::new(&response);
        if models::record(self.name(), &options.models()) {
            let _ = self.session.tx.send(EngineEvent::AgentModelsChanged {
                provider: self.name().to_owned(),
            });
        }
        self.agent = Some(Agent {
            rpc: connection.rpc,
            session_id,
            capabilities,
            options,
            _mcp: mcp,
            mcp_messages,
            launch,
            prompt: None,
            cancelling: false,
        });
        Ok(imported)
    }

    /// smelt's instructions for the session, when the agent takes them.
    fn system_prompt(&mut self, capabilities: &acp::AgentCapabilities) -> Option<Value> {
        if !capabilities.session_capabilities.system_prompt {
            return None;
        }
        let prompt = std::mem::take(&mut self.payload.native_prompt);
        let (mode, text) = match prompt.override_prompt {
            Some(text) => ("override", text),
            None => ("append", prompt.append),
        };
        (!text.trim().is_empty())
            .then(|| json!({"mode": mode, "content": [{"type":"text", "text":text}]}))
    }

    /// Brings the session's model, mode and thought level to the payload's.
    async fn apply_settings(&mut self) -> Result<(), Failure> {
        let Some(agent) = &self.agent else {
            return Ok(());
        };
        if self.payload.mode != self.mode {
            self.policy_revision = self.policy_revision.saturating_add(1);
            self.mode = self.payload.mode.clone();
        }
        let session = agent.session_id.clone();
        let changes = [
            agent
                .options
                .model(&session, &self.payload.model_target.model)
                .map_err(Failure::from)?,
            agent.options.mode(&session, &self.mode),
            agent
                .options
                .effort(&session, &self.payload.reasoning_effort),
        ];
        for change in changes.into_iter().flatten() {
            self.change(change).await?;
        }
        Ok(())
    }

    /// Applies one setting change and takes in the options it returns.
    async fn change(&mut self, change: options::Change) -> Result<(), Failure> {
        let name = self.name().to_owned();
        let Some(agent) = &mut self.agent else {
            return Ok(());
        };
        let response = agent
            .rpc
            .call(change.method, change.params, SETTING_TIMEOUT, |_, _| {})
            .await?
            .map_err(|error| format!("the {name} agent refused a setting: {error}"))?;
        if let Ok(config) = serde_json::from_value(response["configOptions"].clone()) {
            agent.options.replace(config);
        }
        Ok(())
    }

    /// Sends `content` as the session's next prompt.
    async fn prompt(&mut self, content: Vec<Value>) -> Result<(), Failure> {
        let Some(agent) = &mut self.agent else {
            return Ok(());
        };
        let image = agent.capabilities.prompt_capabilities.image;
        if !image && content.iter().any(|block| block["type"] == "image") {
            return Err(format!(
                "the {} agent does not take images",
                self.payload.model_target.provider
            )
            .into());
        }
        let id = agent
            .rpc
            .request(
                "session/prompt",
                json!({"sessionId": agent.session_id, "prompt": content}),
            )
            .await?;
        agent.prompt = Some(id);
        Ok(())
    }

    fn absorb_committed(&mut self) {
        for item in self.transcript.committed.drain(..) {
            self.history.extend(&item);
        }
    }

    /// Records the conversation the agent holds and links its session to it.
    fn commit(&mut self) {
        self.absorb_committed();
        let Some(agent) = &self.agent else {
            return;
        };
        if self.payload.ephemeral {
            return;
        }
        let Ok(command) = self.agent_command() else {
            return;
        };
        if let Err(message) = session::save(
            &self.payload.artifact_dir,
            &agent.session_id,
            &command,
            &self.session.config.cwd,
            &self.history,
        ) {
            let _ = self
                .session
                .tx
                .send(EngineEvent::RequestAuditError { message });
        }
    }

    fn close_turn(&mut self) -> Option<Turn> {
        let withdrawn: Vec<SteerId> = self
            .followups
            .drain(..)
            .filter_map(|followup| followup.steer)
            .collect();
        if let Some(turn) = self.turn.as_ref().filter(|_| !withdrawn.is_empty()) {
            let _ = self
                .session
                .tx
                .send(EngineEvent::Turn(protocol::TurnEvent::Withdrawn {
                    turn_id: turn.id,
                    ids: withdrawn,
                }));
        }
        self.turn.take()
    }

    fn complete(&mut self, interrupted: bool) {
        let Some(turn) = self.close_turn() else {
            return;
        };
        self.commit();
        self.report();
        emit_complete(
            self.session.tx,
            turn.id,
            turn.started.elapsed(),
            interrupted,
        );
        self.transcript.route(self.session_tx());
    }

    /// Cancels the turn. The agent keeps its session; what it answers until
    /// it confirms the cancel belongs to the cancelled turn.
    async fn cancel(&mut self) -> Result<(), Failure> {
        if let Some(agent) = &mut self.agent {
            if agent.prompt.is_some() && !agent.cancelling {
                agent
                    .rpc
                    .notify("session/cancel", json!({"sessionId": agent.session_id}))
                    .await?;
                agent.cancelling = true;
            }
        }
        self.refuse_pending("The turn was cancelled").await?;
        self.transcript.abandon();
        self.absorb_committed();
        if !self.payload.ephemeral {
            // The agent may have done more than smelt saw, so it is never resumed past.
            session::invalidate(&self.payload.artifact_dir);
        }
        if let Some(turn) = self.close_turn() {
            emit_complete(self.session.tx, turn.id, turn.started.elapsed(), true);
            self.transcript.route(self.session_tx());
        }
        self.session.forget_report();
        Ok(())
    }

    /// Waits for the agent to end a cancelled prompt, so its last updates
    /// stay out of the next one. An agent that does not stops.
    async fn await_cancelled(&mut self) -> Result<(), Failure> {
        let deadline = tokio::time::Instant::now() + SETTING_TIMEOUT;
        while let Some(agent) = self.agent.as_mut().filter(|agent| agent.cancelling) {
            match tokio::time::timeout_at(deadline, agent.rpc.read()).await {
                Ok(Ok(Some(incoming))) => self.incoming(incoming).await?,
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => self.retire(None).await,
            }
        }
        Ok(())
    }

    /// Answers every request the agent waits on with a refusal.
    async fn refuse_pending(&mut self, message: &str) -> Result<(), Failure> {
        let gates: Vec<Gate> = self.approvals.drain().map(|(_, gate)| gate).collect();
        // Decisions still due are dropped: their gates are answered here.
        self.gates.clear();
        for gate in gates {
            self.permission_reply(gate, None).await?;
        }
        for call in self.smelt_tools.drain() {
            self.tool_reply(call, protocol::ToolOutcome::new(message.into(), true, None));
        }
        Ok(())
    }

    async fn retire(&mut self, error: Option<&str>) {
        if self.release(error).await {
            self.session.report_released();
        }
    }

    /// Stops the process. Unfinished work unlinks its session, so it is never
    /// resumed with effects smelt did not see. Returns false when none ran.
    async fn release(&mut self, error: Option<&str>) -> bool {
        if self.agent.is_none() {
            return false;
        }
        let _ = self.refuse_pending("The agent stopped").await;
        let busy = self
            .agent
            .as_ref()
            .is_some_and(|agent| agent.prompt.is_some());
        self.transcript
            .finish("The agent stopped before this tool returned", self.now_ms());
        if error.is_some() || busy {
            if !self.payload.ephemeral {
                session::invalidate(&self.payload.artifact_dir);
            }
        } else {
            self.commit();
        }
        if let Some(mut agent) = self.agent.take() {
            agent.rpc.close().await;
        }
        true
    }

    async fn end(mut self, result: Result<(), Failure>) {
        let error = result.err();
        let released = self
            .release(error.as_ref().map(|failure| failure.message.as_str()))
            .await;
        let turn = self
            .close_turn()
            .map(|turn| (turn.id, turn.started.elapsed()));
        self.session.end(turn, error, released);
    }

    async fn drive(&mut self) -> Result<(), Failure> {
        loop {
            self.report();
            if self.agent.is_none() && self.turn.is_none() {
                return Ok(());
            }
            let idle = (self.turn.is_none() && !self.working() && !self.payload.ephemeral)
                .then(|| tokio::time::Instant::now() + self.session.config.native_idle_timeout);
            tokio::select! {
                biased;
                command = self.session.commands.recv() => match command.unwrap_or(UiCommand::EndNativeSession) {
                    UiCommand::StartTurn(payload)
                        if self.turn.is_none()
                            && payload.session_id == self.payload.session_id
                            && crate::native::agent_of(&payload) == Some(AgentKind::Acp) =>
                    {
                        self.payload = *payload;
                        if let Err(failure) = self.open().await {
                            self.close_turn();
                            emit_failure(self.session.tx, failure);
                        }
                    }
                    command => {
                        if !self.command(command).await? {
                            return Ok(());
                        }
                    }
                },
                Some((gate, evaluation)) = self.gates.next(), if !self.gates.is_empty() => {
                    self.gated(gate, evaluation).await?;
                }
                finished = self.smelt_tools.finished() => match finished {
                    Finished::Call(call, outcome) => self.tool_reply(call, outcome),
                    Finished::Core(event) => { let _ = self.live_tx().send(event); }
                },
                _ = until(idle) => self.retire(None).await,
                event = next(&mut self.agent) => match event? {
                    AgentEvent::Mcp(message) => self.mcp_message(message),
                    AgentEvent::Rpc(incoming) => self.incoming(incoming).await?,
                    AgentEvent::Exited => {
                        let name = self.name().to_owned();
                        let message = match &mut self.agent {
                            Some(agent) => agent.rpc.exited(&format!("the {name} agent exited unexpectedly")).await,
                            None => format!("the {name} agent exited unexpectedly."),
                        };
                        return Err(message.into());
                    }
                },
            }
        }
    }

    /// Applies a command that does not open a turn. Returns false when the
    /// session should end.
    async fn command(&mut self, command: UiCommand) -> Result<bool, Failure> {
        match command {
            UiCommand::Cancel => self.cancel().await?,
            UiCommand::EndNativeSession => return Ok(false),
            UiCommand::StartTurn(payload) => {
                *self.session.next_command = Some(UiCommand::StartTurn(payload));
                return Ok(false);
            }
            UiCommand::Steer { .. } if self.turn.is_none() => {}
            UiCommand::Steer { id, input } => self.followups.push(Followup {
                steer: Some(id),
                input,
            }),
            UiCommand::Withdraw { ids } => {
                let mut withdrawn = Vec::new();
                self.followups.retain(|followup| match followup.steer {
                    Some(id) if ids.contains(&id) => {
                        withdrawn.push(id);
                        false
                    }
                    _ => true,
                });
                if let Some(turn) = self.turn.as_ref().filter(|_| !withdrawn.is_empty()) {
                    let _ =
                        self.session
                            .tx
                            .send(EngineEvent::Turn(protocol::TurnEvent::Withdrawn {
                                turn_id: turn.id,
                                ids: withdrawn,
                            }));
                }
            }
            UiCommand::AppendHistoryItem { append } if self.turn.is_some() => {
                if let HistoryItem::Note(note) = append.item {
                    self.followups.push(Followup {
                        steer: None,
                        input: StartTurnInput::note(note),
                    });
                }
            }
            UiCommand::AppendHistoryItem { .. } => {}
            UiCommand::PermissionDecision {
                request_id,
                approved,
                message,
            } => self.decided(request_id, approved, message).await?,
            UiCommand::ToolEvaluationResponse {
                request_id,
                evaluation,
            } => self.evaluated(request_id, evaluation),
            UiCommand::ToolResult {
                request_id,
                content,
                is_error,
                metadata,
                display_content,
                attachments,
                ..
            } => {
                let outcome = protocol::ToolOutcome::from_parts(
                    content,
                    is_error,
                    metadata,
                    display_content,
                    attachments,
                );
                if let Some(call) = self.smelt_tools.ran(request_id) {
                    self.tool_reply(call, outcome);
                }
            }
            UiCommand::UpdateAgentProjectContext(context) => {
                // ACP sessions cannot move; the next turn opens the session in
                // the new workspace.
                self.policy_revision = self.policy_revision.saturating_add(1);
                self.session.config.install_project_context(&context);
            }
            UiCommand::SetMode { mode } if mode != self.mode => {
                self.policy_revision = self.policy_revision.saturating_add(1);
                self.mode = mode;
                let change = self
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.options.mode(&agent.session_id, &self.mode));
                self.send_change(change).await?;
            }
            UiCommand::SetTurnModel { target, .. } => {
                if smelt_llm::BackendKind::agent_of(&target.provider_type) != Some(AgentKind::Acp)
                    || target.provider != self.payload.model_target.provider
                {
                    return Err("Changing agents requires a new turn. Cancel this turn before switching models.".into());
                }
                let change = match &self.agent {
                    Some(agent) => agent.options.model(&agent.session_id, &target.model)?,
                    None => None,
                };
                self.send_change(change).await?;
                self.payload.model_target = *target;
            }
            UiCommand::SetReasoningEffort { effort } => {
                let change = self
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.options.effort(&agent.session_id, &effort));
                self.send_change(change).await?;
                self.payload.reasoning_effort = effort;
            }
            UiCommand::SetFastMode { .. } => {}
            UiCommand::CallCoreTool {
                request_id,
                parent_invocation_id,
                parent_call_id,
                tool_name,
                args,
            } => self.smelt_tools.run_core(
                request_id,
                crate::nested_call(
                    parent_invocation_id,
                    parent_call_id,
                    tool_name,
                    args,
                    smelt_kernel::TurnContext::new(
                        self.payload.session_id.as_str(),
                        self.payload.turn_id,
                        self.smelt_tools.call_cancel(),
                    ),
                ),
                self.session.core_tools,
            ),
            other => self.session.background(other),
        }
        Ok(true)
    }

    /// Sends a setting change during a turn without waiting for it; the
    /// agent reports the options it leads to.
    async fn send_change(&mut self, change: Option<options::Change>) -> Result<(), Failure> {
        if let (Some(agent), Some(change)) = (&mut self.agent, change) {
            agent.rpc.request(change.method, change.params).await?;
        }
        Ok(())
    }

    async fn incoming(&mut self, incoming: Incoming) -> Result<(), Failure> {
        let now_ms = self.now_ms();
        let Some(agent) = &mut self.agent else {
            return Ok(());
        };
        match incoming {
            Incoming::Response { id, result } if agent.prompt == Some(id) => {
                agent.prompt = None;
                if std::mem::take(&mut agent.cancelling) {
                    return Ok(());
                }
                self.answered(result, now_ms).await
            }
            // A setting changed during a turn. One the agent refused stays
            // as it was, and the next turn applies it again.
            Incoming::Response { result, .. } => {
                if let Some(config) = result.ok().and_then(|response| {
                    serde_json::from_value(response["configOptions"].clone()).ok()
                }) {
                    agent.options.replace(config);
                }
                Ok(())
            }
            Incoming::Notification { method, params } if method == "session/update" => {
                let Ok(notification) = serde_json::from_value::<acp::SessionNotification>(params)
                else {
                    return Ok(());
                };
                if notification.session_id != agent.session_id || agent.cancelling {
                    return Ok(());
                }
                match notification.update {
                    acp::SessionUpdate::ConfigOptionUpdate(update) => {
                        agent.options.replace(update.config_options);
                    }
                    acp::SessionUpdate::CurrentModeUpdate(update) => {
                        agent.options.mode_changed(&update.current_mode_id);
                    }
                    update => self.transcript.update(update, now_ms),
                }
                Ok(())
            }
            Incoming::Notification { .. } => Ok(()),
            Incoming::Request { id, method, params } if method == "session/request_permission" => {
                match serde_json::from_value::<acp::RequestPermissionRequest>(params) {
                    Ok(request) if !agent.cancelling => {
                        self.permission_request(id, request, now_ms)
                    }
                    Ok(_) => {
                        agent
                            .rpc
                            .respond(&id, json!({"outcome": {"outcome": "cancelled"}}))
                            .await?;
                    }
                    Err(error) => {
                        agent
                            .rpc
                            .reject(&id, RpcError::invalid_params(error.to_string()))
                            .await?;
                    }
                }
                Ok(())
            }
            Incoming::Request { id, method, .. } => {
                agent
                    .rpc
                    .reject(
                        &id,
                        RpcError::method_not_found(format!("smelt does not offer {method}")),
                    )
                    .await?;
                Ok(())
            }
            Incoming::Invalid => Ok(()),
        }
    }

    /// Ends the agent's answer to the prompt. Follow-ups sent meanwhile go
    /// out as the next prompt of the same turn.
    async fn answered(
        &mut self,
        result: Result<Value, RpcError>,
        now_ms: u64,
    ) -> Result<(), Failure> {
        self.transcript.finish(
            "The agent ended its answer before this tool returned",
            now_ms,
        );
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                self.close_turn();
                emit_error(self.session.tx, format!("{}: {error}", self.name()));
                return Ok(());
            }
        };
        let stop = serde_json::from_value::<acp::StopReason>(response["stopReason"].clone())
            .unwrap_or(acp::StopReason::EndTurn);
        let problem = match stop {
            acp::StopReason::MaxTokens => Some("the agent reached its output token limit"),
            acp::StopReason::MaxTurnRequests => {
                Some("the agent reached its request limit for the turn")
            }
            acp::StopReason::Refusal => Some("the agent refused to continue"),
            _ => None,
        };
        if let Some(problem) = problem {
            self.commit();
            self.close_turn();
            emit_error(self.session.tx, format!("{}: {problem}", self.name()));
            return Ok(());
        }
        if stop == acp::StopReason::Cancelled {
            self.complete(true);
            return Ok(());
        }
        if self.followups.is_empty() {
            self.complete(false);
            return Ok(());
        }
        let followups = std::mem::take(&mut self.followups);
        let mut content = Vec::new();
        let mut steers = (Vec::new(), Vec::new());
        for followup in followups {
            content.extend(user_content(&followup.input.provider_content())?);
            let item = input_history(&followup.input);
            match followup.steer {
                Some(id) => {
                    steers.0.push(id);
                    steers.1.push(item);
                }
                None => self.transcript.append(item),
            }
        }
        if !steers.0.is_empty() {
            self.transcript.steered(steers.0, steers.1);
        }
        self.prompt(content).await
    }
}

enum AgentEvent {
    Rpc(Incoming),
    Mcp(http::Message),
    Exited,
}

/// The agent's next message, or a call to smelt's MCP server.
async fn next(agent: &mut Option<Agent>) -> Result<AgentEvent, Failure> {
    let Some(agent) = agent else {
        return std::future::pending().await;
    };
    let mcp = async {
        match &mut agent.mcp_messages {
            Some(messages) => messages.recv().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        incoming = agent.rpc.read() => Ok(incoming?.map_or(AgentEvent::Exited, AgentEvent::Rpc)),
        Some(message) = mcp => Ok(AgentEvent::Mcp(message)),
    }
}

/// What the agent gets for a turn's input. A continuation has no history
/// item, so the prompt that starts it stays out of the transcript.
fn prompt_content(input: &StartTurnInput) -> Result<Vec<Value>, Failure> {
    if is_continuation(input) {
        return user_content(&Content::text(CONTINUE_PROMPT));
    }
    user_content(&input.provider_content())
}

fn user_content(content: &Content) -> Result<Vec<Value>, Failure> {
    match content {
        Content::Text(text) => Ok(vec![json!({"type":"text", "text":text})]),
        Content::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                protocol::ContentPart::Text { text } => Ok(json!({"type":"text", "text":text})),
                protocol::ContentPart::ImageUrl { url, .. } => {
                    let (mime, data) = protocol::image::split_data_url(url)
                        .ok_or("ACP agents take image attachments as base64 data URLs")?;
                    Ok(json!({"type":"image", "mimeType":mime, "data":data}))
                }
            })
            .collect(),
    }
}
