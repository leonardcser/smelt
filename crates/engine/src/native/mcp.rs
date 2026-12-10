//! The "smelt" MCP server agents reach smelt's own tools through. The
//! transport is the agent's: Claude Code tunnels messages through its control
//! channel, and ACP agents connect over HTTP.

use protocol::{ToolDef, ToolOutcome};
use serde_json::{json, Value};
use std::collections::HashMap;

/// The server's name; agents prefix the tools they call through it with it.
pub(crate) const SERVER_NAME: &str = "smelt";

/// What a message to the server asks of it.
pub(crate) enum Request {
    /// A JSON-RPC response to send back at once.
    Reply(Value),
    /// A call of smelt tool `name`; its result goes back as [`tool_result`].
    Call {
        id: Value,
        name: String,
        args: HashMap<String, Value>,
    },
    /// A notification, which gets no response.
    Notification,
}

/// Reads `message`; `tools` lists the tools the server offers now.
pub(crate) fn request(message: &Value, tools: impl FnOnce() -> Vec<Value>) -> Request {
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        return Request::Notification;
    };
    let result = match message["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
        }),
        Some("tools/list") => json!({ "tools": tools() }),
        Some("tools/call") => {
            let Some(name) = message["params"]["name"].as_str() else {
                return Request::Reply(error(&id, -32602, "tools/call has no tool name"));
            };
            let args = message["params"]["arguments"]
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            return Request::Call {
                id,
                name: name.to_owned(),
                args,
            };
        }
        Some("ping") => json!({}),
        _ => return Request::Reply(error(&id, -32601, "Method not found")),
    };
    Request::Reply(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// A tool as the server lists it.
pub(crate) fn tool(name: &str, description: &str, parameters: &Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": parameters})
}

/// The tools the server lists: `exposed` Lua tools, then the dispatcher's
/// tools no Lua tool shadows.
pub(crate) fn tool_list<'a>(
    exposed: impl Iterator<Item = &'a ToolDef>,
    all: &[ToolDef],
    dispatcher: &dyn crate::tools::ToolDispatcher,
) -> Vec<Value> {
    let mut tools: Vec<Value> = exposed
        .map(|tool| self::tool(&tool.name, &tool.description, &tool.parameters))
        .collect();
    tools.extend(
        dispatcher
            .definitions()
            .into_iter()
            .filter(|tool| !all.iter().any(|lua| lua.name == tool.function.name))
            .map(|tool| {
                self::tool(
                    &tool.function.name,
                    &tool.function.description,
                    &tool.function.parameters,
                )
            }),
    );
    tools
}

/// The response to call `id` that returned `result`.
pub(crate) fn tool_result(id: &Value, result: &ToolOutcome) -> Value {
    let mut blocks = vec![json!({"type":"text", "text":result.content})];
    for attachment in &result.attachments {
        if attachment.modality() == protocol::ToolAttachmentModality::Image {
            blocks.push(json!({
                "type": "image",
                "mimeType": attachment.mime(),
                "data": attachment.base64_data(),
            }));
        }
    }
    json!({"jsonrpc":"2.0", "id":id, "result":{"content":blocks, "isError":result.is_error}})
}

pub(crate) fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}
