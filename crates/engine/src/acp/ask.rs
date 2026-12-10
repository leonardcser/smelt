//! Helper requests, such as a session title, answered by the agent in a
//! session of its own that runs no tools.

use super::connect::Connection;
use super::{options, SETTING_TIMEOUT};
use crate::jsonrpc::Incoming;
use crate::native::{imported_history, Failure};
use crate::{agent, EngineConfig, EngineEventSender};
use agent_client_protocol_schema::v1 as acp;
use protocol::{Content, EngineEvent};
use serde_json::json;
use smelt_llm::CancellationToken;
use std::collections::HashMap;
use std::time::Duration;

/// Answers a helper request in a session of its own.
pub(crate) fn spawn_ask(
    config: &EngineConfig,
    task: agent::AskTask,
    tx: &EngineEventSender,
    cancel: CancellationToken,
) {
    let cwd = config.cwd.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = tokio::select! {
            result = auxiliary(&cwd, &task, &tx) => result,
            _ = cancel.cancelled() => Err("cancelled".into()),
        };
        let (message, error) = match result {
            Ok(text) => {
                let message = protocol::Message::assistant(Some(Content::text(text)), None, None);
                if message.is_empty_answer() {
                    (None, Some(protocol::EngineAskError::empty_answer(None)))
                } else {
                    (Some(message), None)
                }
            }
            Err(failure) => (
                None,
                Some(protocol::EngineAskError {
                    kind: if cancel.is_cancelled() {
                        protocol::EngineAskErrorKind::Cancelled
                    } else {
                        failure.kind
                    },
                    message: failure.message,
                }),
            ),
        };
        let _ = tx.send(EngineEvent::EngineAskResponse {
            id: task.id,
            message,
            error,
        });
    });
}

async fn auxiliary(
    cwd: &std::path::Path,
    task: &agent::AskTask,
    tx: &EngineEventSender,
) -> Result<String, Failure> {
    let command = task
        .target
        .agent
        .as_ref()
        .ok_or("ACP providers need a command to start their agent")?;
    let name = &task.target.provider;
    let mut connection = Connection::open(name, command, cwd, &HashMap::new()).await?;
    let result = async {
        let (session_id, session) = connection
            .new_session(json!({"cwd": cwd, "mcpServers": []}))
            .await?;
        let rpc = &mut connection.rpc;
        let options = options::Options::new(&session);
        if let Ok(Some(change)) = options.model(&session_id, &task.target.model) {
            let _ = rpc.call(change.method, change.params, SETTING_TIMEOUT, |_, _| {}).await?;
        }
        let mut prompt = format!("{}\n\n", task.system);
        if let Some(inherited) = &task.inherited {
            prompt.push_str(&imported_history(&inherited.items));
            prompt.push_str("\n\n");
        }
        for message in &task.messages {
            if let Some(content) = &message.content {
                prompt.push_str(&content.text_content());
                prompt.push('\n');
            }
        }
        let id = rpc
            .request(
                "session/prompt",
                json!({"sessionId": session_id, "prompt": [{"type":"text", "text":prompt}]}),
            )
            .await?;
        let mut text = String::new();
        let deadline = tokio::time::sleep(Duration::from_secs(180));
        tokio::pin!(deadline);
        loop {
            let incoming = tokio::select! {
                incoming = rpc.read() => incoming?,
                _ = &mut deadline => return Err(Failure::from(format!("the {name} agent did not answer in time"))),
            };
            match incoming {
                None => return Err(format!("the {name} agent exited before it answered").into()),
                Some(Incoming::Response { id: answered, result }) if answered == id => {
                    result.map_err(|error| format!("{name}: {error}"))?;
                    return Ok(text);
                }
                Some(Incoming::Notification { method, params }) if method == "session/update" => {
                    if let Ok(notification) = serde_json::from_value::<acp::SessionNotification>(params) {
                        if let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update {
                            if let acp::ContentBlock::Text(chunk) = chunk.content {
                                if task.stream {
                                    let _ = tx.send(EngineEvent::EngineAskDelta { id: task.id, delta: chunk.text.clone() });
                                }
                                text.push_str(&chunk.text);
                            }
                        }
                    }
                }
                Some(Incoming::Request { id, method, .. }) if method == "session/request_permission" => {
                    rpc.respond(&id, json!({"outcome": {"outcome": "cancelled"}})).await?;
                }
                Some(Incoming::Request { id, .. }) => rpc.reject(&id, crate::jsonrpc::RpcError::method_not_found("smelt offers no tools here")).await?,
                Some(_) => {}
            }
        }
    }
    .await;
    connection.rpc.close().await;
    result
}
