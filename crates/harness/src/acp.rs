//! `smelt --acp`: smelt as an Agent Client Protocol agent on stdio, so editors
//! such as Zed run it as their agent.
//!
//! One session is open at a time. A prompt for another saved session closes
//! the open one and continues that one.

use std::collections::{HashMap, VecDeque};

use engine::acp_schema as acp;
use engine::jsonrpc::{self, Incoming, RpcError};
use engine::ndjson::{Frame, FrameReader, FrameWriter};
use protocol::{Content, EngineEvent};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::runner::{Approval, ApprovalPrompt, Client, ClientInput, Runner, TurnEnd};
use smelt_core::messages::MessageKind;
use smelt_session::{SessionListQuery, SessionPersistence};

/// The ACP version smelt speaks.
const PROTOCOL_VERSION: u64 = 1;
const ALLOW: &str = "allow";
const ALLOW_ALWAYS: &str = "allow_always";
const REJECT: &str = "reject";

/// The client: what smelt writes to it, and its requests.
pub struct AcpClient<R> {
    reader: FrameReader<R>,
    /// To the task that writes to the client; closed once writing failed.
    out: tokio::sync::mpsc::UnboundedSender<Value>,
    session_id: String,
    next_request_id: u64,
    /// Approval requests the client has not answered: JSON-RPC id to the
    /// engine's request id.
    approvals: HashMap<u64, u64>,
    /// Requests that arrived during a prompt, served once it ends.
    deferred: VecDeque<(Value, String, Value)>,
    /// Why the running prompt failed.
    error: Option<String>,
    closed: bool,
}

impl<R: AsyncBufRead + Unpin> AcpClient<R> {
    fn new(reader: R, out: tokio::sync::mpsc::UnboundedSender<Value>) -> Self {
        Self {
            reader: FrameReader::new("the client", reader),
            out,
            session_id: String::new(),
            next_request_id: 0,
            approvals: HashMap::new(),
            deferred: VecDeque::new(),
            error: None,
            closed: false,
        }
    }

    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }

    fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(jsonrpc::response(id, result));
    }

    fn update(&self, update: Value) {
        self.send(jsonrpc::notification(
            "session/update",
            json!({"sessionId": self.session_id, "update": update}),
        ));
    }

    fn chunk(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
        }
    }

    /// The next message, or `None` once the client closed its output or
    /// stopped reading smelt's. Answers messages that are not JSON-RPC.
    async fn next(&mut self) -> Option<Incoming> {
        while !self.closed {
            let frame = tokio::select! {
                frame = self.reader.read() => frame,
                () = self.out.closed() => Ok(None),
            };
            let invalid = match frame {
                Ok(Some(Frame::Json(frame))) => match jsonrpc::parse(frame) {
                    Some(Incoming::Invalid) => {
                        RpcError::new(RpcError::INVALID_REQUEST, "not a JSON-RPC 2.0 message")
                    }
                    Some(incoming) => return Some(incoming),
                    None => continue,
                },
                Ok(Some(Frame::Malformed)) => RpcError::new(RpcError::PARSE_ERROR, "not JSON"),
                Ok(None) | Err(_) => {
                    self.closed = true;
                    continue;
                }
            };
            self.respond(&Value::Null, Err(invalid));
        }
        None
    }
}

impl<R: AsyncBufRead + Unpin> Client for AcpClient<R> {
    fn event(&mut self, event: &EngineEvent) {
        match event {
            EngineEvent::TextDelta { delta } => self.chunk("agent_message_chunk", delta),
            EngineEvent::Text { content } => self.chunk("agent_message_chunk", content),
            EngineEvent::ReasoningPartDelta {
                kind: protocol::ReasoningKind::Raw,
                delta,
                ..
            } => self.chunk("agent_thought_chunk", delta),
            EngineEvent::ReasoningPartFinished {
                kind: protocol::ReasoningKind::Summary,
                content,
                ..
            }
            | EngineEvent::Reasoning { content, .. } => {
                self.chunk("agent_thought_chunk", content);
            }
            EngineEvent::ToolStarted {
                call_id,
                tool_name,
                args,
                ..
            } => self.update(tool_call(call_id, tool_name, args, "in_progress", None)),
            EngineEvent::ToolFinished {
                call_id, result, ..
            } => self.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": if result.is_error { "failed" } else { "completed" },
                "content": text_content(&result.content),
            })),
            EngineEvent::ToolRejected {
                call_id,
                tool_name,
                args,
                result,
                ..
            } => self.update(tool_call(
                call_id,
                tool_name,
                args,
                "failed",
                Some(&result.content),
            )),
            EngineEvent::TurnPreparationError { message, .. }
            | EngineEvent::TurnError { message, .. } => {
                self.error = Some(message.clone());
            }
            _ => {}
        }
    }

    fn ask_approval(&mut self, prompt: &ApprovalPrompt<'_>) -> Option<Approval> {
        self.next_request_id += 1;
        let id = self.next_request_id;
        self.approvals.insert(id, prompt.request_id);
        let call = tool_call(
            prompt.call_id,
            prompt.tool_name,
            prompt.args,
            "pending",
            None,
        );
        self.send(jsonrpc::request(
            id,
            "session/request_permission",
            json!({
                "sessionId": self.session_id,
                "toolCall": call,
                "options": [
                    {"optionId": ALLOW, "name": "Allow", "kind": "allow_once"},
                    {"optionId": ALLOW_ALWAYS, "name": "Always allow", "kind": "allow_always"},
                    {"optionId": REJECT, "name": "Reject", "kind": "reject_once"},
                ],
            }),
        ));
        None
    }

    fn notice(&mut self, kind: MessageKind, body: &str) {
        if self.session_id.is_empty() {
            // Nothing is open to show it in: editors keep an agent's stderr in their logs.
            eprintln!("{}: {body}", kind.as_str());
        } else if kind != MessageKind::Info {
            self.chunk(
                "agent_message_chunk",
                &format!("\n{}: {body}\n", kind.as_str()),
            );
        }
    }

    fn warn(&mut self, message: &str) {
        self.notice(MessageKind::Warning, message);
    }

    fn turn_error(&mut self, message: &str) {
        self.error = Some(message.to_owned());
    }

    async fn input(&mut self) -> ClientInput {
        loop {
            let Some(incoming) = self.next().await else {
                // The client is gone: stop the prompt.
                return ClientInput::Cancel;
            };
            match incoming {
                Incoming::Notification { method, .. } if method == "session/cancel" => {
                    return ClientInput::Cancel;
                }
                Incoming::Response { id, result } => {
                    let Some(request_id) = self.approvals.remove(&id) else {
                        continue;
                    };
                    let selected = result
                        .ok()
                        .and_then(|result| {
                            serde_json::from_value::<acp::RequestPermissionResponse>(result).ok()
                        })
                        .and_then(|response| match response.outcome {
                            acp::RequestPermissionOutcome::Selected(selected) => {
                                Some(selected.option_id.0)
                            }
                            _ => None,
                        });
                    let selected = selected.as_deref();
                    let approved = matches!(selected, Some(ALLOW | ALLOW_ALWAYS));
                    return ClientInput::Approval {
                        request_id,
                        approval: Approval {
                            approved,
                            for_session: selected == Some(ALLOW_ALWAYS),
                            message: (!approved).then(|| "the user rejected this call".into()),
                        },
                    };
                }
                Incoming::Request { id, method, .. } if method == "session/prompt" => {
                    self.respond(
                        &id,
                        Err(RpcError::invalid_params("a prompt is already running")),
                    );
                }
                Incoming::Request { id, method, params } => {
                    self.deferred.push_back((id, method, params));
                }
                Incoming::Notification { .. } | Incoming::Invalid => {}
            }
        }
    }
}

/// A `tool_call` update for a smelt tool call.
fn tool_call(
    call_id: &str,
    tool_name: &str,
    args: &HashMap<String, Value>,
    status: &str,
    output: Option<&str>,
) -> Value {
    let mut call = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": tool_title(tool_name, args),
        "kind": tool_kind(tool_name),
        "status": status,
        "rawInput": args,
    });
    let path = ["file_path", "path"]
        .iter()
        .find_map(|key| args.get(*key)?.as_str());
    if let Some(path) = path {
        call["locations"] = json!([{"path": path}]);
    }
    if let Some(output) = output {
        call["content"] = text_content(output);
    }
    call
}

/// How the client groups smelt tool `tool_name`.
fn tool_kind(tool_name: &str) -> acp::ToolKind {
    match tool_name {
        "read_file" => acp::ToolKind::Read,
        "write_file" | "edit_file" | "edit_notebook" => acp::ToolKind::Edit,
        "grep" | "glob" => acp::ToolKind::Search,
        "bash" => acp::ToolKind::Execute,
        "web_fetch" | "web_search" => acp::ToolKind::Fetch,
        _ => acp::ToolKind::Other,
    }
}

/// The tool name and the argument that says most about the call.
fn tool_title(tool_name: &str, args: &HashMap<String, Value>) -> String {
    let detail = [
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
    ]
    .iter()
    .find_map(|key| args.get(*key)?.as_str());
    match detail {
        Some(detail) => format!("{tool_name}: {}", first_line(detail)),
        None => tool_name.to_owned(),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

fn text_content(text: &str) -> Value {
    if text.is_empty() {
        return json!([]);
    }
    json!([{"type": "content", "content": {"type": "text", "text": text}}])
}

/// What a prompt asks, as smelt content: text, with linked and embedded
/// resources as text, and images.
fn prompt_content(blocks: Vec<acp::ContentBlock>) -> Content {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            acp::ContentBlock::Text(block) => text.push(block.text),
            acp::ContentBlock::ResourceLink(link) => {
                text.push(format!("[{}]({})", link.name, link.uri));
            }
            acp::ContentBlock::Resource(resource) => match resource.resource {
                acp::EmbeddedResourceResource::TextResourceContents(contents) => {
                    text.push(format!("{}:\n```\n{}\n```", contents.uri, contents.text));
                }
                acp::EmbeddedResourceResource::BlobResourceContents(contents) => {
                    text.push(format!("[{}]", contents.uri));
                }
                _ => {}
            },
            acp::ContentBlock::Image(image) => {
                let label = image.uri.clone().unwrap_or_else(|| "image".into());
                images.push((
                    label,
                    format!("data:{};base64,{}", image.mime_type, image.data),
                ));
            }
            _ => {}
        }
    }
    Content::with_images(text.join("\n\n"), images)
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError::invalid_params(error.to_string()))
}

type Served = Result<Value, RpcError>;

/// Serves the client on `reader` and `writer` until it closes its output or
/// `shutdown` is notified, then stops the engine. Returns why the session
/// could not be saved, if it could not.
pub async fn serve<R, W>(
    core: smelt_core::Core,
    prompt_inputs: smelt_core::prompt_inputs::PromptInputs,
    lua: smelt_core::lua::LuaRuntime,
    persistence: SessionPersistence,
    reader: R,
    writer: W,
    shutdown: std::sync::Arc<tokio::sync::Notify>,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut outgoing) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writing = tokio::spawn(async move {
        let mut frames = FrameWriter::new("the client", writer);
        while let Some(message) = outgoing.recv().await {
            if frames.write(&message).await.is_err() {
                break;
            }
        }
    });
    let ephemeral = persistence.is_ephemeral();
    let mut agent = Agent {
        runner: Runner::new(
            core,
            AcpClient::new(reader, out),
            prompt_inputs,
            lua,
            persistence,
        ),
        ephemeral,
    };
    loop {
        let incoming = tokio::select! {
            incoming = agent.runner.client.next() => incoming,
            _ = shutdown.notified() => break,
        };
        let Some(incoming) = incoming else { break };
        agent.serve(incoming).await;
        while let Some((id, method, params)) = agent.runner.client.deferred.pop_front() {
            agent.serve(Incoming::Request { id, method, params }).await;
        }
    }
    let closed = agent.runner.close().await;
    agent.runner.core.engine.shutdown().await;
    drop(agent);
    let _ = writing.await;
    closed
}

struct Agent<R> {
    runner: Runner<AcpClient<R>>,
    /// Whether sessions are never saved.
    ephemeral: bool,
}

impl<R: AsyncBufRead + Unpin> Agent<R> {
    async fn serve(&mut self, incoming: Incoming) {
        let Incoming::Request { id, method, params } = incoming else {
            return;
        };
        let served = match method.as_str() {
            "initialize" => Ok(self.initialize()),
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(params).await,
            "session/load" => self.load_session(params).await,
            "session/list" => self.list_sessions(params),
            "session/set_mode" => self.set_mode(params),
            "session/prompt" => self.prompt(params).await,
            _ => Err(RpcError::method_not_found(format!(
                "smelt does not offer {method}"
            ))),
        };
        self.runner.client.respond(&id, served);
    }

    fn initialize(&self) -> Value {
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "embeddedContext": true},
                "sessionCapabilities": {"list": {}},
            },
            "authMethods": [],
            "agentInfo": {"name": "smelt", "version": env!("CARGO_PKG_VERSION")},
        })
    }

    /// Fails unless `cwd` is where smelt runs: one process serves one project.
    fn check_cwd(&self, cwd: &std::path::Path) -> Result<(), RpcError> {
        let here = self.runner.core.env.cwd();
        let same = |path: &std::path::Path| std::fs::canonicalize(path).ok();
        if same(cwd) == same(&here) {
            return Ok(());
        }
        Err(RpcError::invalid_params(format!(
            "smelt serves {}; start it in {} for this session",
            here.display(),
            cwd.display()
        )))
    }

    fn modes(&self) -> Value {
        let modes: Vec<Value> = self
            .runner
            .lua
            .mode_names()
            .iter()
            .map(|mode| json!({"id": mode.as_str(), "name": mode.as_str()}))
            .collect();
        json!({
            "currentModeId": self.runner.core.config.mode.as_str(),
            "availableModes": modes,
        })
    }

    async fn open(&mut self, id: Option<&str>) -> Result<(), RpcError> {
        let internal = RpcError::internal;
        let persistence = if self.ephemeral {
            SessionPersistence::ephemeral().map_err(|error| internal(error.to_string()))?
        } else {
            SessionPersistence::Persistent
        };
        self.runner
            .replace_session(persistence)
            .await
            .map_err(internal)?;
        if let Some(id) = id {
            self.runner.resume(id).map_err(internal)?;
        }
        self.runner.client.session_id = self.runner.session_id().to_owned();
        Ok(())
    }

    async fn new_session(&mut self, params: Value) -> Served {
        let request: acp::NewSessionRequest = parse(params)?;
        self.check_cwd(&request.cwd)?;
        self.open(None).await?;
        Ok(json!({"sessionId": self.runner.session_id(), "modes": self.modes()}))
    }

    async fn load_session(&mut self, params: Value) -> Served {
        let request: acp::LoadSessionRequest = parse(params)?;
        self.check_cwd(&request.cwd)?;
        self.open(Some(&*request.session_id.0)).await?;
        let history = self.runner.history().map_err(RpcError::internal)?;
        replay(&self.runner.client, &history);
        Ok(json!({"modes": self.modes()}))
    }

    fn list_sessions(&self, params: Value) -> Served {
        let cwd = params["cwd"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| self.runner.core.env.cwd().to_string_lossy().into_owned());
        let cursor = params["cursor"]
            .as_str()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| RpcError::invalid_params("unknown cursor"))?;
        let page = self
            .runner
            .core
            .sessions
            .list_page(SessionListQuery {
                limit: 100,
                cursor,
                cwd: Some(cwd.clone()),
            })
            .map_err(|error| RpcError::internal(error.to_string()))?;
        let sessions: Vec<Value> = page
            .sessions
            .iter()
            .map(|session| {
                let updated = chrono::DateTime::from_timestamp_millis(session.updated_at_ms as i64)
                    .map(|time| time.to_rfc3339());
                json!({
                    "sessionId": session.id,
                    "cwd": session.cwd.as_deref().unwrap_or(&cwd),
                    "title": session.title.as_deref().or(session.first_user_message.as_deref()),
                    "updatedAt": updated,
                })
            })
            .collect();
        let next_cursor = page
            .next_cursor
            .map(|cursor| serde_json::to_string(&cursor).unwrap_or_default());
        Ok(json!({"sessions": sessions, "nextCursor": next_cursor}))
    }

    fn set_mode(&mut self, params: Value) -> Served {
        let mode = params["modeId"].as_str().unwrap_or_default();
        self.runner
            .set_mode(mode)
            .map_err(RpcError::invalid_params)?;
        Ok(json!({}))
    }

    async fn prompt(&mut self, params: Value) -> Served {
        let request: acp::PromptRequest = parse(params)?;
        if request.session_id.0.as_ref() != self.runner.session_id() {
            self.open(Some(&*request.session_id.0)).await?;
        }
        self.runner.client.error = None;
        let end = self.runner.run_turn(prompt_content(request.prompt)).await;
        let client = &mut self.runner.client;
        // Answers that arrive after the turn settle nothing.
        client.approvals.clear();
        let error = client.error.take();
        match end {
            TurnEnd::Completed => Ok(json!({"stopReason": "end_turn"})),
            TurnEnd::Interrupted => Ok(json!({"stopReason": "cancelled"})),
            TurnEnd::NotStarted | TurnEnd::Failed => Err(RpcError::internal(
                error.unwrap_or_else(|| "the turn failed".into()),
            )),
        }
    }
}

/// Sends a loaded session's history to the client as updates.
fn replay<R: AsyncBufRead + Unpin>(client: &AcpClient<R>, history: &[protocol::HistoryItem]) {
    for item in history {
        match item {
            protocol::HistoryItem::User { content, .. } => {
                client.chunk("user_message_chunk", &content.text_content());
            }
            protocol::HistoryItem::Assistant(step) => {
                if let Some(reasoning) = &step.reasoning {
                    client.chunk("agent_thought_chunk", reasoning);
                }
                if let Some(content) = &step.content {
                    client.chunk("agent_message_chunk", &content.text_content());
                }
                for call in &step.invocations {
                    let args: HashMap<String, Value> =
                        serde_json::from_str(&call.arguments).unwrap_or_default();
                    let status = if call.result.is_error {
                        "failed"
                    } else {
                        "completed"
                    };
                    client.update(tool_call(
                        &call.call_id,
                        &call.name,
                        &args,
                        status,
                        Some(&call.result.content),
                    ));
                }
            }
            protocol::HistoryItem::System { .. } | protocol::HistoryItem::Note(_) => {}
        }
    }
}
