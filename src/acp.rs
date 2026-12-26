//! `smelt --acp`: an [Agent Client Protocol](https://agentclientprotocol.com)
//! agent over stdio, for editors.
//!
//! It runs no session. Like any UI, it shows sessions that run in processes of
//! their own, so an editor joins one that is open in a terminal, and closing
//! the editor ends nothing that still works.

mod editor;
mod thread;
mod transcript;

use editor::Editor;
use engine::acp::schema;
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::AgentMode;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use smelt_control::wire::Operation;
use smelt_control::{Host, Image, Prompt, SessionChange};
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use smelt_jsonrpc::{self as jsonrpc, Incoming, RpcError};
use smelt_session::{SessionListQuery, SessionStorage};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thread::Thread;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::{mpsc, Mutex, Notify};

/// The ACP version smelt speaks.
const PROTOCOL_VERSION: u64 = 1;

type Served = Result<Value, RpcError>;

/// How sessions start for the editor.
pub struct Sessions {
    pub host: Host,
    /// The launch flags each one gets.
    pub flags: Vec<OsString>,
    pub cwd: PathBuf,
}

/// Serves the editor on `reader` and `writer` until it closes its output or
/// `shutdown` is notified.
pub async fn serve(
    sessions: Sessions,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin + Send + 'static,
    shutdown: Arc<Notify>,
) {
    let (out, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let writing = tokio::spawn(async move {
        let mut frames = FrameWriter::new("the client", writer);
        while let Some(message) = outgoing.recv().await {
            if frames.write(&message).await.is_err() {
                break;
            }
        }
    });
    let agent = Agent {
        editor: Editor::new(out),
        sessions,
        threads: Mutex::default(),
    };
    let mut reader = FrameReader::new("the client", reader);
    {
        let mut serving = FuturesUnordered::new();
        loop {
            let frame = tokio::select! {
                // A request goes as far as it can before the next one is read,
                // so a cancellation finds the prompt it is about.
                biased;
                Some(()) = serving.next() => continue,
                () = shutdown.notified() => break,
                () = agent.editor.closed() => break,
                frame = reader.read() => frame,
            };
            let invalid = match frame {
                Ok(Some(Frame::Json(frame))) => match jsonrpc::parse(frame) {
                    Some(Incoming::Invalid) => {
                        RpcError::new(RpcError::INVALID_REQUEST, "not a JSON-RPC 2.0 message")
                    }
                    Some(incoming) => {
                        serving.push(agent.take(incoming));
                        continue;
                    }
                    None => continue,
                },
                Ok(Some(Frame::Malformed)) => RpcError::new(RpcError::PARSE_ERROR, "not JSON"),
                Ok(None) | Err(_) => break,
            };
            agent.editor.respond(&Value::Null, Err(invalid));
        }
    }
    for thread in agent.threads.into_inner().into_values() {
        thread.leave().await;
    }
    drop(agent.editor);
    let _ = writing.await;
}

struct Agent {
    editor: Editor,
    sessions: Sessions,
    /// The sessions the editor shows, by ID.
    threads: Mutex<HashMap<String, Arc<Thread>>>,
}

impl Agent {
    async fn take(&self, incoming: Incoming) {
        match incoming {
            Incoming::Request { id, method, params } if method == "session/prompt" => {
                if let Err(error) = self.prompt(&id, params).await {
                    self.editor.respond(&id, Err(error));
                }
            }
            Incoming::Request { id, method, params } => {
                let served = self.serve(&method, params).await;
                self.editor.respond(&id, served);
            }
            Incoming::Response { id, result } => self.editor.answered(id, result),
            Incoming::Notification { method, params } if method == "session/cancel" => {
                let id = params["sessionId"].as_str().unwrap_or_default();
                let thread = self.threads.lock().await.get(id).cloned();
                if let Some(thread) = thread {
                    thread.cancel().await;
                }
            }
            Incoming::Notification { .. } | Incoming::Invalid => {}
        }
    }

    async fn serve(&self, method: &str, params: Value) -> Served {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "embeddedContext": true},
                    "sessionCapabilities": {"list": {}},
                },
                "authMethods": [],
                "agentInfo": {"name": "smelt", "version": env!("CARGO_PKG_VERSION")},
            })),
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(parse(params)?).await,
            "session/load" => self.load_session(parse(params)?).await,
            "session/list" => self.list_sessions(params).await,
            "session/set_mode" => self.set_mode(params).await,
            _ => Err(RpcError::method_not_found(format!(
                "smelt does not offer {method}"
            ))),
        }
    }

    async fn new_session(&self, request: schema::NewSessionRequest) -> Served {
        let now = protocol::clock::unix_ms(std::time::SystemTime::now());
        let id = smelt_session::new_session_id(now, std::process::id());
        let thread = self.open(&id, Some(&request.cwd), false).await?;
        Ok(json!({"sessionId": id, "modes": thread.modes().await?}))
    }

    async fn load_session(&self, request: schema::LoadSessionRequest) -> Served {
        let found = self.sessions.host.find(&request.session_id).await;
        let found = found.map_err(|error| RpcError::invalid_params(error.to_string()))?;
        let id = found.session().to_owned();
        // Showing it again repeats everything it holds.
        let shown = self.threads.lock().await.remove(&id);
        if let Some(thread) = shown {
            thread.leave().await;
        }
        let thread = self.open(&id, None, true).await?;
        Ok(json!({"modes": thread.modes().await?}))
    }

    /// The session `id` as the editor shows it, which runs from now on. With
    /// `replay` the editor hears first what it holds.
    async fn open(
        &self,
        id: &str,
        cwd: Option<&Path>,
        replay: bool,
    ) -> Result<Arc<Thread>, RpcError> {
        let mut threads = self.threads.lock().await;
        if let Some(thread) = threads.get(id).filter(|thread| thread.is_open()) {
            return Ok(thread.clone());
        }
        let Sessions { host, flags, .. } = &self.sessions;
        let shown = host.show(id, flags, cwd).await;
        shown.map_err(|error| RpcError::internal(error.to_string()))?;
        let thread = Thread::open(host.session(id), self.editor.clone(), replay).await?;
        threads.insert(id.to_owned(), thread.clone());
        Ok(thread)
    }

    async fn list_sessions(&self, params: Value) -> Served {
        let cwd = params["cwd"].as_str().map_or_else(
            || self.sessions.cwd.to_string_lossy().into_owned(),
            str::to_owned,
        );
        let cursor = params["cursor"].as_str().map(serde_json::from_str);
        let cursor = cursor
            .transpose()
            .map_err(|_| RpcError::invalid_params("unknown cursor"))?;
        let query = SessionListQuery {
            limit: 100,
            cursor,
            cwd: Some(cwd.clone()),
        };
        let page = tokio::task::spawn_blocking(|| SessionStorage::in_state_dir().list_page(query));
        let page = page
            .await
            .map_err(|error| RpcError::internal(error.to_string()))?
            .map_err(|error| RpcError::internal(error.to_string()))?;
        let sessions = page.sessions.iter().map(|session| {
            let updated = chrono::DateTime::from_timestamp_millis(session.updated_at_ms as i64);
            json!({
                "sessionId": session.id,
                "cwd": session.cwd.as_deref().unwrap_or(&cwd),
                "title": session.title.as_deref().or(session.first_user_message.as_deref()),
                "updatedAt": updated.map(|time| time.to_rfc3339()),
            })
        });
        let sessions: Vec<_> = sessions.collect();
        let next_cursor = page
            .next_cursor
            .map(|cursor| serde_json::to_string(&cursor).unwrap_or_default());
        Ok(json!({"sessions": sessions, "nextCursor": next_cursor}))
    }

    async fn set_mode(&self, params: Value) -> Served {
        let id = params["sessionId"].as_str().unwrap_or_default();
        let mode = AgentMode::parse(params["modeId"].as_str().unwrap_or_default())
            .ok_or_else(|| RpcError::invalid_params("invalid mode"))?;
        let thread = self.open(id, None, false).await?;
        let change = Operation::Change(SessionChange::SetMode { mode });
        let changed = thread.client.call(change).await;
        changed.map_err(|error| RpcError::invalid_params(error.to_string()))?;
        Ok(json!({}))
    }

    /// Fails before the session has the prompt, or else answers it.
    async fn prompt(&self, id: &Value, params: Value) -> Result<(), RpcError> {
        let request: schema::PromptRequest = parse(params)?;
        let thread = self.open(&request.session_id, None, false).await?;
        thread.prompt(id, prompt(request.prompt)).await;
        Ok(())
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError::invalid_params(error.to_string()))
}

/// What the editor asks: text, with linked and embedded resources as text, and
/// images.
fn prompt(blocks: Vec<schema::ContentBlock>) -> Prompt {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            schema::ContentBlock::Text(block) => text.push(block.text),
            schema::ContentBlock::ResourceLink(link) => {
                text.push(format!("[{}]({})", link.name, link.uri));
            }
            schema::ContentBlock::Resource(resource) => match resource.resource {
                schema::ResourceContents::Text {
                    uri,
                    text: contents,
                } => text.push(format!("{uri}:\n```\n{contents}\n```")),
                schema::ResourceContents::Blob { uri, .. } => text.push(format!("[{uri}]")),
            },
            schema::ContentBlock::Image(image) => images.push(Image {
                label: image.uri.clone().unwrap_or_else(|| "image".into()),
                url: format!("data:{};base64,{}", image.mime_type, image.data),
                at: None,
            }),
            schema::ContentBlock::Other => {}
        }
    }
    Prompt {
        text: text.join("\n\n"),
        images,
        pasted: false,
    }
}
