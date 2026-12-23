//! `smelt --acp` runs smelt as an Agent Client Protocol agent over stdio.
//!
//! The ACP client uses one [`SessionHandle`]. A prompt for another saved
//! session closes the open one and continues that one.

use protocol::{EngineEvent, TurnEvent};
use std::collections::{HashMap, VecDeque};

use engine::acp::schema as acp;
use protocol::Content;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use smelt_jsonrpc::{self as jsonrpc, Incoming, RpcError};
use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::session::{
    Approval, ApprovalChoice, ApprovalRequest, Open, Prompt, SessionEvent, SessionEvents,
    SessionHandle, SessionInfo, TurnEnd,
};
use smelt_core::messages::MessageKind;
use smelt_session::SessionListQuery;

/// The ACP version smelt speaks.
const PROTOCOL_VERSION: u64 = 1;
const ALLOW: &str = "allow";
const ALLOW_ALWAYS: &str = "allow_always";
const REJECT: &str = "reject";

/// The editor: what smelt writes to it, and its requests.
struct AcpClient<R> {
    reader: FrameReader<R>,
    /// To the task that writes to the client; closed once writing failed.
    out: tokio::sync::mpsc::UnboundedSender<Value>,
    session_id: String,
    next_request_id: u64,
    /// Approval requests the client has not answered: JSON-RPC id to the
    /// session's request id.
    approvals: HashMap<u64, u64>,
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

    /// Shows what the running turn did; keeps why it failed in `error`.
    fn event(&self, event: &EngineEvent, error: &mut Option<String>) {
        match event {
            EngineEvent::Turn(TurnEvent::TextDelta { delta }) => {
                self.chunk("agent_message_chunk", delta)
            }
            EngineEvent::Turn(TurnEvent::Text { content }) => {
                self.chunk("agent_message_chunk", content)
            }
            EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                kind: protocol::ReasoningKind::Raw,
                delta,
                ..
            }) => self.chunk("agent_thought_chunk", delta),
            EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
                kind: protocol::ReasoningKind::Summary,
                content,
                ..
            })
            | EngineEvent::Turn(TurnEvent::Reasoning { content, .. }) => {
                self.chunk("agent_thought_chunk", content);
            }
            EngineEvent::Turn(TurnEvent::ToolStarted {
                call_id,
                tool_name,
                args,
                ..
            }) => self.update(tool_call(call_id, tool_name, args, "in_progress", None)),
            EngineEvent::Turn(TurnEvent::ToolFinished {
                call_id, result, ..
            }) => self.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": if result.is_error { "failed" } else { "completed" },
                "content": text_content(&result.content),
            })),
            EngineEvent::Turn(TurnEvent::ToolRejected {
                call_id,
                tool_name,
                args,
                result,
                ..
            }) => self.update(tool_call(
                call_id,
                tool_name,
                args,
                "failed",
                Some(&result.content),
            )),
            EngineEvent::TurnPreparationError { message, .. }
            | EngineEvent::Turn(TurnEvent::TurnError { message, .. }) => {
                *error = Some(message.clone());
            }
            _ => {}
        }
    }

    fn ask_approval(&mut self, request: &ApprovalRequest) {
        self.next_request_id += 1;
        let id = self.next_request_id;
        self.approvals.insert(id, request.request_id);
        let call = tool_call(
            &request.call_id,
            &request.tool_name,
            &request.args,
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
    }

    /// The approval the client's answer to request `id` gives, with the
    /// session's request id it answers.
    fn approval(&mut self, id: u64, result: Result<Value, RpcError>) -> Option<(u64, Approval)> {
        let request_id = self.approvals.remove(&id)?;
        let selected = result
            .ok()
            .and_then(|result| {
                serde_json::from_value::<acp::RequestPermissionResponse>(result).ok()
            })
            .and_then(|response| match response.outcome {
                acp::RequestPermissionOutcome::Selected { option_id } => Some(option_id),
                acp::RequestPermissionOutcome::Cancelled => None,
            });
        let approval = match selected.as_deref() {
            Some(ALLOW) => Approval {
                choice: ApprovalChoice::Yes,
                message: None,
            },
            Some(ALLOW_ALWAYS) => Approval {
                choice: ApprovalChoice::Session,
                message: None,
            },
            _ => Approval::denied("the user rejected this call"),
        };
        Some((request_id, approval))
    }

    fn notice(&self, kind: MessageKind, body: &str) {
        if self.session_id.is_empty() {
            // Nothing is open to show it in: editors keep an agent's stderr in their logs.
            eprintln!("{}: {body}", kind.as_str());
        } else if matches!(kind, MessageKind::Warning | MessageKind::Error) {
            self.chunk(
                "agent_message_chunk",
                &format!("\n{}: {body}\n", kind.as_str()),
            );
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
                acp::ResourceContents::Text {
                    uri,
                    text: contents,
                } => {
                    text.push(format!("{uri}:\n```\n{contents}\n```"));
                }
                acp::ResourceContents::Blob { uri, .. } => text.push(format!("[{uri}]")),
            },
            acp::ContentBlock::Image(image) => {
                let label = image.uri.clone().unwrap_or_else(|| "image".into());
                images.push((
                    label,
                    format!("data:{};base64,{}", image.mime_type, image.data),
                ));
            }
            acp::ContentBlock::Other => {}
        }
    }
    Content::with_images(text.join("\n\n"), images)
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError::invalid_params(error.to_string()))
}

type Served = Result<Value, RpcError>;

/// Serves the client on `reader` and `writer` until it closes its output or
/// `shutdown` is notified, then closes the session. Returns why the session
/// could not be saved, if it could not.
pub async fn serve<R, W>(
    handle: SessionHandle,
    events: SessionEvents,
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
    let mut agent = Agent {
        client: AcpClient::new(reader, out),
        handle,
        events,
        deferred: VecDeque::new(),
    };
    let closed = {
        loop {
            let incoming = tokio::select! {
                incoming = agent.client.next() => incoming,
                Some(event) = agent.events.next() => {
                    agent.between_prompts(event);
                    continue;
                }
                _ = shutdown.notified() => break,
            };
            let Some(incoming) = incoming else { break };
            agent.serve(incoming).await;
            while let Some((id, method, params)) = agent.deferred.pop_front() {
                agent.serve(Incoming::Request { id, method, params }).await;
            }
        }
        let closed = agent.handle.clone().close().await;
        drop(agent);
        closed
    };
    let _ = writing.await;
    closed
}

struct Agent<R> {
    client: AcpClient<R>,
    handle: SessionHandle,
    events: SessionEvents,
    /// Requests that arrived during a prompt, served once it ends.
    deferred: VecDeque<(Value, String, Value)>,
}

impl<R: AsyncBufRead + Unpin> Agent<R> {
    /// Shows `event` and keeps why a turn failed in `error`. Returns how the
    /// client's own turn ended.
    fn show(&mut self, event: SessionEvent, error: &mut Option<String>) -> Option<TurnEnd> {
        match event {
            SessionEvent::Output(event) => self.client.event(&event, error),
            SessionEvent::Approval(request) => self.client.ask_approval(&request),
            SessionEvent::Notice { kind, body } => self.client.notice(kind, &body),
            SessionEvent::TurnEnded(end) => return Some(end),
        }
        None
    }

    /// Shows what the session does while no prompt runs, such as a turn a
    /// plugin started.
    fn between_prompts(&mut self, event: SessionEvent) {
        let mut error = None;
        self.show(event, &mut error);
        if let Some(error) = error {
            self.client.notice(MessageKind::Error, &error);
        }
    }

    fn answer(&mut self, id: u64, result: Result<Value, RpcError>) {
        if let Some((request_id, approval)) = self.client.approval(id, result) {
            self.handle.answer(request_id, approval);
        }
    }

    async fn serve(&mut self, incoming: Incoming) {
        let (id, method, params) = match incoming {
            Incoming::Request { id, method, params } => (id, method, params),
            Incoming::Response { id, result } => return self.answer(id, result),
            Incoming::Notification { method, .. } if method == "session/cancel" => {
                return self.handle.cancel();
            }
            Incoming::Notification { .. } | Incoming::Invalid => return,
        };
        let served = match method.as_str() {
            "initialize" => Ok(self.initialize()),
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(params).await,
            "session/load" => self.load_session(params).await,
            "session/list" => self.list_sessions(params).await,
            "session/set_mode" => self.set_mode(params).await,
            "session/prompt" => self.prompt(params).await,
            _ => Err(RpcError::method_not_found(format!(
                "smelt does not offer {method}"
            ))),
        };
        self.client.respond(&id, served);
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

    async fn info(&self) -> Result<SessionInfo, RpcError> {
        self.handle.info().await.map_err(RpcError::internal)
    }

    /// Fails unless `cwd` is where smelt runs: one process serves one project.
    async fn check_cwd(&self, cwd: &std::path::Path) -> Result<(), RpcError> {
        let here = self.info().await?.cwd;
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

    async fn open(&mut self, id: Option<&str>) -> Result<SessionInfo, RpcError> {
        let open = id.map_or(Open::New, |id| Open::Resume(id.to_owned()));
        let info = self.handle.open(open).await.map_err(RpcError::internal)?;
        self.client.session_id.clone_from(&info.id);
        Ok(info)
    }

    async fn new_session(&mut self, params: Value) -> Served {
        let request: acp::NewSessionRequest = parse(params)?;
        self.check_cwd(&request.cwd).await?;
        let info = self.open(None).await?;
        Ok(json!({"sessionId": info.id, "modes": modes(&info)}))
    }

    async fn load_session(&mut self, params: Value) -> Served {
        let request: acp::LoadSessionRequest = parse(params)?;
        self.check_cwd(&request.cwd).await?;
        let info = self.open(Some(&request.session_id)).await?;
        let history = self.handle.history().await.map_err(RpcError::internal)?;
        replay(&self.client, &history);
        Ok(json!({"modes": modes(&info)}))
    }

    async fn list_sessions(&self, params: Value) -> Served {
        let cwd = match params["cwd"].as_str() {
            Some(cwd) => cwd.to_owned(),
            None => self.info().await?.cwd.to_string_lossy().into_owned(),
        };
        let cursor = params["cursor"]
            .as_str()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| RpcError::invalid_params("unknown cursor"))?;
        let page = self
            .handle
            .list(SessionListQuery {
                limit: 100,
                cursor,
                cwd: Some(cwd.clone()),
            })
            .await
            .map_err(RpcError::internal)?;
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

    async fn set_mode(&self, params: Value) -> Served {
        let mode = params["modeId"].as_str().unwrap_or_default();
        self.handle
            .set_mode(
                protocol::AgentMode::parse(mode)
                    .ok_or_else(|| RpcError::invalid_params("invalid mode"))?,
            )
            .await
            .map_err(RpcError::invalid_params)?;
        Ok(json!({}))
    }

    async fn prompt(&mut self, params: Value) -> Served {
        let request: acp::PromptRequest = parse(params)?;
        if request.session_id != self.client.session_id {
            self.open(Some(&request.session_id)).await?;
        }
        let receipt = self
            .handle
            .send(Prompt::Content(prompt_content(request.prompt)));
        let mut error = None;
        let end = loop {
            tokio::select! {
                event = self.events.next() => match event {
                    Some(event) => if let Some(end) = self.show(event, &mut error) {
                        break end;
                    },
                    None => return Err(RpcError::internal("the session ended")),
                },
                incoming = self.client.next(), if !self.client.closed => match incoming {
                    // The client is gone: stop the prompt.
                    None => { receipt.cancel(); }
                    Some(Incoming::Notification { method, .. }) if method == "session/cancel" => {
                        receipt.cancel();
                    }
                    Some(Incoming::Response { id, result }) => self.answer(id, result),
                    Some(Incoming::Request { id, method, .. }) if method == "session/prompt" => {
                        self.client.respond(
                            &id,
                            Err(RpcError::invalid_params("a prompt is already running")),
                        );
                    }
                    Some(Incoming::Request { id, method, params }) => {
                        self.deferred.push_back((id, method, params));
                    }
                    Some(Incoming::Notification { .. } | Incoming::Invalid) => {}
                },
            }
        };
        // Answers that arrive after the turn settle nothing.
        self.client.approvals.clear();
        match end {
            TurnEnd::Complete => Ok(json!({"stopReason": "end_turn"})),
            TurnEnd::Cancelled => Ok(json!({"stopReason": "cancelled"})),
            TurnEnd::NotStarted | TurnEnd::Errored { .. } => Err(RpcError::internal(
                error.unwrap_or_else(|| "the turn failed".into()),
            )),
        }
    }
}

fn modes(info: &SessionInfo) -> Value {
    let modes: Vec<Value> = info
        .modes
        .iter()
        .map(|mode| json!({"id": mode, "name": mode}))
        .collect();
    json!({
        "currentModeId": info.mode,
        "availableModes": modes,
    })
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
            protocol::HistoryItem::System { .. }
            | protocol::HistoryItem::Summary { .. }
            | protocol::HistoryItem::Note(_) => {}
        }
    }
}
