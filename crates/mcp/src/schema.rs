//! The parts of the MCP wire format smelt reads. Fields smelt does not use
//! are left out and ignored when a server sends them.

use serde::Deserialize;
use serde_json::Value;

/// The protocol version smelt asks for in `initialize`.
pub(crate) const PROTOCOL_VERSION: &str = "2025-11-25";

/// The protocol versions smelt was written against. A server may answer
/// `initialize` with another; smelt still talks to it, since the parts it
/// uses have stayed stable across versions.
pub(crate) const KNOWN_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The `initialize` result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    pub(crate) protocol_version: String,
    #[serde(default)]
    pub(crate) server_info: Option<Implementation>,
    #[serde(default)]
    pub(crate) instructions: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Implementation {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) version: String,
}

/// One page of a `tools/list` result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListToolsResult {
    pub(crate) tools: Vec<Tool>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tool {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) input_schema: Value,
    #[serde(default)]
    pub(crate) annotations: Option<ToolAnnotations>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolAnnotations {
    #[serde(default)]
    pub(crate) read_only_hint: Option<bool>,
}

/// The `tools/call` result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallToolResult {
    #[serde(default)]
    pub(crate) content: Vec<ContentBlock>,
    #[serde(default)]
    pub(crate) structured_content: Option<Value>,
    #[serde(default)]
    pub(crate) is_error: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Audio {
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: ResourceContents,
    },
    ResourceLink {
        uri: String,
    },
    /// A content type from a protocol version smelt does not know.
    #[serde(other)]
    Unknown,
}

/// What an embedded resource holds.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum ResourceContents {
    Text { text: String },
    Blob { blob: String },
    Unknown(serde::de::IgnoredAny),
}
