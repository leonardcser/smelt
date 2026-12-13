//! The Agent Client Protocol (version 1) messages smelt reads, with only the
//! fields it uses (<https://agentclientprotocol.com/protocol/v1>).
//!
//! Reading is as lenient as the protocol asks: unknown fields are ignored,
//! unknown kinds of update, content and option read as `Other`, optional
//! fields that do not fit read as absent, and list items that do not fit are
//! dropped, so newer agents and clients still work.

use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// A `session/update` notification.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNotification {
    pub session_id: String,
    pub update: SessionUpdate,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub enum SessionUpdate {
    AgentMessageChunk(ContentChunk),
    AgentThoughtChunk(ContentChunk),
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCallUpdate),
    CurrentModeUpdate(CurrentModeUpdate),
    ConfigOptionUpdate(ConfigOptionUpdate),
    UsageUpdate(UsageUpdate),
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub struct ContentChunk {
    pub content: ContentBlock,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentModeUpdate {
    pub current_mode_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionUpdate {
    #[serde(deserialize_with = "valid_items")]
    pub config_options: Vec<SessionConfigOption>,
}

#[derive(Debug, Deserialize)]
pub struct UsageUpdate {
    /// Tokens currently in context.
    pub used: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text(TextContent),
    Image(ImageContent),
    ResourceLink(ResourceLink),
    Resource(EmbeddedResource),
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextContent {
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String,
    pub mime_type: String,
    #[serde(default, deserialize_with = "or_default")]
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResourceLink {
    pub name: String,
    pub uri: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedResource {
    pub resource: ResourceContents,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResourceContents {
    Text { uri: String, text: String },
    Blob { uri: String, blob: String },
}

/// A tool call the agent started.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub tool_call_id: String,
    pub title: String,
    #[serde(default, deserialize_with = "or_default")]
    pub kind: ToolKind,
    #[serde(default, deserialize_with = "or_default")]
    pub status: ToolCallStatus,
    #[serde(default, deserialize_with = "valid_items")]
    pub content: Vec<ToolCallContent>,
    #[serde(default, deserialize_with = "valid_items")]
    pub locations: Vec<ToolCallLocation>,
    #[serde(default, deserialize_with = "or_default")]
    pub raw_input: Option<Value>,
    #[serde(default, deserialize_with = "or_default")]
    pub raw_output: Option<Value>,
}

/// What changed about a tool call; absent fields stay as they were.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate {
    pub tool_call_id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub kind: Option<ToolKind>,
    #[serde(default, deserialize_with = "or_default")]
    pub status: Option<ToolCallStatus>,
    #[serde(default, deserialize_with = "or_default")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "valid_items_if_any")]
    pub content: Option<Vec<ToolCallContent>>,
    #[serde(default, deserialize_with = "valid_items_if_any")]
    pub locations: Option<Vec<ToolCallLocation>>,
    #[serde(default, deserialize_with = "or_default")]
    pub raw_input: Option<Value>,
    #[serde(default, deserialize_with = "or_default")]
    pub raw_output: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCallContent {
    Content {
        content: ContentBlock,
    },
    Diff(Diff),
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diff {
    pub path: String,
    #[serde(default, deserialize_with = "or_default")]
    pub old_text: Option<String>,
    pub new_text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallLocation {
    pub path: String,
}

/// A `session/request_permission` request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionRequest {
    pub tool_call: ToolCallUpdate,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub kind: PermissionOptionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[serde(other)]
    Other,
}

/// The client's answer to `session/request_permission`.
#[derive(Debug, Deserialize)]
pub struct RequestPermissionResponse {
    pub outcome: RequestPermissionOutcome,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RequestPermissionOutcome {
    Cancelled,
    #[serde(rename_all = "camelCase")]
    Selected {
        option_id: String,
    },
}

/// What an agent can do, from its `initialize` response.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    #[serde(default, deserialize_with = "or_default")]
    pub load_session: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub prompt_capabilities: PromptCapabilities,
    #[serde(default, deserialize_with = "or_default")]
    pub mcp_capabilities: McpCapabilities,
    #[serde(default, deserialize_with = "or_default")]
    pub session_capabilities: SessionCapabilities,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PromptCapabilities {
    #[serde(default, deserialize_with = "or_default")]
    pub image: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpCapabilities {
    #[serde(default, deserialize_with = "or_default")]
    pub http: bool,
}

/// The optional session methods an agent offers; each is offered by an object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCapabilities {
    #[serde(default, deserialize_with = "offered")]
    pub resume: bool,
    #[serde(default, deserialize_with = "offered")]
    pub system_prompt: bool,
}

/// A setting of the session, as `session/new` and config updates list it.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionConfigOption {
    pub id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub category: Option<SessionConfigOptionCategory>,
    #[serde(flatten)]
    pub kind: SessionConfigKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionConfigOptionCategory {
    Mode,
    Model,
    ThoughtLevel,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionConfigKind {
    Select(SessionConfigSelect),
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigSelect {
    pub current_value: String,
    /// The choices, with any groups the agent sorts them into flattened.
    #[serde(deserialize_with = "select_options")]
    pub options: Vec<SessionConfigSelectOption>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionConfigSelectOption {
    pub value: String,
    pub name: String,
    #[serde(default, deserialize_with = "or_default")]
    pub description: Option<String>,
}

/// The modes of agents that offer them as a list of their own rather than
/// as a config option.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModeState {
    pub current_mode_id: String,
    #[serde(deserialize_with = "valid_items")]
    pub available_modes: Vec<SessionMode>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionMode {
    pub id: String,
    pub name: String,
}

/// Why the agent ended its answer to a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

/// A `session/new` request.
#[derive(Debug, Deserialize)]
pub struct NewSessionRequest {
    pub cwd: PathBuf,
}

/// A `session/load` request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionRequest {
    pub cwd: PathBuf,
    pub session_id: String,
}

/// A `session/prompt` request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRequest {
    pub session_id: String,
    pub prompt: Vec<ContentBlock>,
}

/// The value as `T`, or `T`'s default when it does not fit.
fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

/// The items of a list that fit `T`; empty for anything but a list.
fn valid_items<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(valid_items_if_any(deserializer)?.unwrap_or_default())
}

/// The items of a list that fit `T`, or `None` for anything but a list.
fn valid_items_if_any<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|item| T::deserialize(item).ok())
                .collect(),
        ),
        _ => None,
    })
}

/// Whether an optional capability is offered: an object says it is.
fn offered<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(deserializer)?.is_object())
}

/// A select's choices, which agents list either directly or in groups.
fn select_options<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SessionConfigSelectOption>, D::Error> {
    #[derive(Deserialize)]
    struct Group {
        #[serde(deserialize_with = "valid_items")]
        options: Vec<SessionConfigSelectOption>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Options {
        Ungrouped(Vec<SessionConfigSelectOption>),
        Grouped(Vec<Group>),
    }
    Ok(match Options::deserialize(deserializer)? {
        Options::Ungrouped(options) => options,
        Options::Grouped(groups) => groups.into_iter().flat_map(|group| group.options).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn update(value: Value) -> SessionUpdate {
        serde_json::from_value::<SessionNotification>(json!({"sessionId": "s", "update": value}))
            .unwrap()
            .update
    }

    #[test]
    fn session_updates_read_by_their_tag_and_unknown_ones_read_as_other() {
        let chunk = update(json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "hi", "annotations": {"priority": 1}}}));
        assert!(
            matches!(chunk, SessionUpdate::AgentMessageChunk(ContentChunk { content: ContentBlock::Text(text) }) if text.text == "hi")
        );
        let audio = update(json!({"sessionUpdate": "agent_thought_chunk",
            "content": {"type": "audio", "data": "AA", "mimeType": "audio/wav"}}));
        assert!(matches!(
            audio,
            SessionUpdate::AgentThoughtChunk(ContentChunk {
                content: ContentBlock::Other
            })
        ));
        let mode = update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"}));
        assert!(
            matches!(mode, SessionUpdate::CurrentModeUpdate(update) if update.current_mode_id == "plan")
        );
        let usage = update(
            json!({"sessionUpdate": "usage_update", "used": 53000, "size": 200000,
            "cost": {"amount": 0.045, "currency": "USD"}}),
        );
        assert!(matches!(
            usage,
            SessionUpdate::UsageUpdate(UsageUpdate { used: 53000 })
        ));
        let plan = update(json!({"sessionUpdate": "plan", "entries": []}));
        assert!(matches!(plan, SessionUpdate::Other));
        let future = update(json!({"sessionUpdate": "something_new", "x": 1}));
        assert!(matches!(future, SessionUpdate::Other));
    }

    #[test]
    fn tool_calls_keep_what_fits_and_default_the_rest() {
        let SessionUpdate::ToolCall(call) = update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_001",
            "title": "Editing a.rs",
            "kind": "teleport",
            "status": "sleeping",
            "content": [
                {"type": "content", "content": {"type": "text", "text": "done"}},
                {"type": "diff", "path": "/w/a.rs", "oldText": null, "newText": "new"},
                {"type": "terminal", "terminalId": "t1"},
                {"type": "diff", "path": "/w/b.rs"},
            ],
            "locations": [{"path": "/w/a.rs", "line": 3}, {"line": 4}],
            "rawInput": {"path": "/w/a.rs"},
            "_meta": {"x": 1},
        })) else {
            panic!("not a tool call");
        };
        assert_eq!(call.tool_call_id, "call_001");
        assert_eq!(call.kind, ToolKind::Other);
        assert_eq!(call.status, ToolCallStatus::Pending);
        assert_eq!(call.content.len(), 3);
        assert!(
            matches!(&call.content[0], ToolCallContent::Content { content: ContentBlock::Text(text) } if text.text == "done")
        );
        assert!(matches!(&call.content[1], ToolCallContent::Diff(diff)
            if diff.path == "/w/a.rs" && diff.old_text.is_none() && diff.new_text == "new"));
        assert!(matches!(call.content[2], ToolCallContent::Other));
        assert_eq!(call.locations.len(), 1);
        assert_eq!(call.raw_input, Some(json!({"path": "/w/a.rs"})));
        assert_eq!(call.raw_output, None);

        let SessionUpdate::ToolCallUpdate(update) = update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_001",
            "status": "completed",
            "content": "not a list",
        })) else {
            panic!("not a tool call update");
        };
        assert_eq!(update.status, Some(ToolCallStatus::Completed));
        assert_eq!(update.kind, None);
        assert!(update.content.is_none() && update.locations.is_none());
    }

    #[test]
    fn permission_requests_tolerate_unknown_option_kinds() {
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "s",
            "toolCall": {"toolCallId": "call_001", "kind": "execute", "title": "ls"},
            "options": [
                {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                {"optionId": "later", "name": "Ask later", "kind": "defer"},
            ],
        }))
        .unwrap();
        assert_eq!(request.tool_call.kind, Some(ToolKind::Execute));
        assert_eq!(request.options[0].kind, PermissionOptionKind::AllowOnce);
        assert_eq!(request.options[1].kind, PermissionOptionKind::Other);

        let response: RequestPermissionResponse =
            serde_json::from_value(json!({"outcome": {"outcome": "selected", "optionId": "yes"}}))
                .unwrap();
        assert!(
            matches!(response.outcome, RequestPermissionOutcome::Selected { option_id } if option_id == "yes")
        );
    }

    #[test]
    fn config_options_flatten_groups_and_skip_options_that_do_not_fit() {
        let update: ConfigOptionUpdate = serde_json::from_value(json!({"configOptions": [
            {"id": "model", "name": "Model", "category": "model", "type": "select",
             "currentValue": "pro", "options": [
                {"group": "fast", "name": "Fast", "options": [{"value": "flash", "name": "Flash"}]},
                {"group": "deep", "name": "Deep", "options": [
                    {"value": "pro", "name": "Pro", "description": 7}, {"name": "broken"}]}]},
            {"id": "auto", "name": "Auto", "category": "_custom", "type": "boolean", "currentValue": true},
            {"id": "speed", "name": "Speed", "type": "slider"},
            {"name": "no id", "type": "select", "currentValue": "a", "options": []},
        ]}))
        .unwrap();
        let [model, auto, speed] = &update.config_options[..] else {
            panic!("{:?}", update.config_options);
        };
        assert_eq!(model.category, Some(SessionConfigOptionCategory::Model));
        let SessionConfigKind::Select(select) = &model.kind else {
            panic!("not a select");
        };
        let values: Vec<_> = select
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect();
        assert_eq!(values, ["flash", "pro"]);
        assert_eq!(select.options[1].description, None);
        assert_eq!(auto.category, Some(SessionConfigOptionCategory::Other));
        assert!(matches!(auto.kind, SessionConfigKind::Other));
        assert!(matches!(speed.kind, SessionConfigKind::Other));
    }

    #[test]
    fn capabilities_read_what_fits() {
        let capabilities: AgentCapabilities = serde_json::from_value(json!({
            "loadSession": "yes",
            "promptCapabilities": {"image": true, "audio": true},
            "mcpCapabilities": {"http": true, "sse": false},
            "sessionCapabilities": {"resume": {}, "systemPrompt": null, "list": {}},
        }))
        .unwrap();
        assert!(!capabilities.load_session);
        assert!(capabilities.prompt_capabilities.image);
        assert!(capabilities.mcp_capabilities.http);
        assert!(capabilities.session_capabilities.resume);
        assert!(!capabilities.session_capabilities.system_prompt);
    }
}
