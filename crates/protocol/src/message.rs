//! Conversation messages and roles.

use crate::content::Content;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reasoning_content: Option<String>,
    /// Provider-native reasoning blocks and raw-reasoning replay metadata.
    /// Anthropic needs the original `thinking` /
    /// `redacted_thinking` blocks (with their `signature`) prepended to the
    /// assistant content; OpenAI Responses needs the original `reasoning`
    /// items (with `id` + `encrypted_content`) re-sent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reasoning_details: Option<Vec<ReasoningBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Whether this tool result is an error. Only meaningful for `Role::Tool`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Structured metadata for tool results. Only meaningful for `Role::Tool`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_metadata: Option<serde_json::Value>,
    /// Files a tool result shows the model. Only meaningful for `Role::Tool`.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub attachments: Vec<ToolAttachment>,
}

/// Provider-native reasoning block or internal Chat Completions replay metadata.
/// `provider` identifies the wire API so other serializers can skip it;
/// `data` holds the native block JSON or the raw reasoning field and origin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningBlock {
    pub provider: String,
    pub data: serde_json::Value,
}

impl ReasoningBlock {
    pub const ANTHROPIC: &'static str = "anthropic";
    pub const OPENAI_RESPONSES: &'static str = "openai_responses";
    /// Internal origin marker for raw Chat Completions reasoning, never a wire block.
    pub const CHAT_COMPLETIONS: &'static str = "chat_completions";
}

impl Message {
    /// Whether an answer has neither text nor tool calls to act on.
    pub fn is_empty_answer(&self) -> bool {
        self.tool_calls.as_ref().is_none_or(Vec::is_empty)
            && self
                .content
                .as_ref()
                .is_none_or(|content| smelt_text::trim_whitespace(content.as_text()).is_empty())
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::system_content(Content::text(text))
    }

    pub fn system_content(content: Content) -> Self {
        Self {
            role: Role::System,
            content: Some(content),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    pub fn user(content: Content) -> Self {
        Self {
            role: Role::User,
            content: Some(content),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    pub fn assistant(
        content: Option<Content>,
        reasoning: Option<String>,
        tool_calls: Option<Vec<ToolCall>>,
    ) -> Self {
        Self::assistant_with_reasoning(content, reasoning, None, tool_calls)
    }

    pub fn assistant_with_reasoning(
        content: Option<Content>,
        reasoning: Option<String>,
        reasoning_details: Option<Vec<ReasoningBlock>>,
        tool_calls: Option<Vec<ToolCall>>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content,
            reasoning_content: reasoning,
            reasoning_details,
            tool_calls,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    pub fn tool(call_id: String, content: impl Into<String>, is_error: bool) -> Self {
        Self::tool_with_metadata(call_id, content, is_error, None)
    }

    pub fn tool_with_metadata(
        call_id: String,
        content: impl Into<String>,
        is_error: bool,
        metadata: Option<serde_json::Value>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: Some(Content::text(content)),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: Some(call_id),
            is_error,
            tool_metadata: metadata,
            attachments: Vec::new(),
        }
    }

    /// This tool result with the files it shows the model.
    pub fn with_attachments(mut self, attachments: Vec<ToolAttachment>) -> Self {
        self.attachments = attachments;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolAttachmentModality {
    Image,
    Pdf,
}

pub const IMAGE_TOOL_ATTACHMENT_MIME_TYPES: &[&str] =
    &["image/png", "image/jpeg", "image/gif", "image/webp"];

pub fn supports_image_tool_attachment_mime(mime: &str) -> bool {
    IMAGE_TOOL_ATTACHMENT_MIME_TYPES
        .iter()
        .any(|supported| mime.eq_ignore_ascii_case(supported))
}

pub fn supports_tool_attachment_mime(modality: ToolAttachmentModality, mime: &str) -> bool {
    match modality {
        ToolAttachmentModality::Image => supports_image_tool_attachment_mime(mime),
        ToolAttachmentModality::Pdf => mime.eq_ignore_ascii_case("application/pdf"),
    }
}

impl ToolAttachmentModality {
    /// The input modality name models declare, such as `image`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Pdf => "pdf",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "image" => Some(Self::Image),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
}

/// A file a tool result shows the model, as a base64 data URL. Its data URL
/// always starts with `data:{mime};base64,`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawToolAttachment")]
pub struct ToolAttachment {
    modality: ToolAttachmentModality,
    mime: String,
    /// Shared, so clones and the transcript keep one copy of a large file.
    #[serde(with = "arc_string")]
    data_url: std::sync::Arc<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Deserialize)]
struct RawToolAttachment {
    modality: ToolAttachmentModality,
    mime: String,
    data_url: String,
    #[serde(default)]
    label: Option<String>,
}

impl TryFrom<RawToolAttachment> for ToolAttachment {
    type Error = InvalidToolAttachment;

    fn try_from(raw: RawToolAttachment) -> Result<Self, Self::Error> {
        Self::new(raw.modality, raw.mime, raw.data_url, raw.label)
    }
}

/// A data URL that does not hold base64 data of the attachment's MIME type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidToolAttachment {
    expected_prefix: String,
}

impl std::fmt::Display for InvalidToolAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tool attachment data URL must start with `{}`",
            self.expected_prefix
        )
    }
}

impl std::error::Error for InvalidToolAttachment {}

impl ToolAttachment {
    pub fn new(
        modality: ToolAttachmentModality,
        mime: impl Into<String>,
        data_url: String,
        label: Option<String>,
    ) -> Result<Self, InvalidToolAttachment> {
        let mime = mime.into();
        let expected_prefix = format!("data:{mime};base64,");
        if !data_url.starts_with(&expected_prefix) {
            return Err(InvalidToolAttachment { expected_prefix });
        }
        Ok(Self {
            modality,
            mime,
            data_url: data_url.into(),
            label,
        })
    }

    /// An attachment of base64 `data` with the given MIME type.
    pub fn from_base64(
        modality: ToolAttachmentModality,
        mime: impl Into<String>,
        data: &str,
        label: Option<String>,
    ) -> Self {
        let mime = mime.into();
        let data_url = format!("data:{mime};base64,{data}");
        Self {
            modality,
            mime,
            data_url: data_url.into(),
            label,
        }
    }

    pub fn modality(&self) -> ToolAttachmentModality {
        self.modality
    }

    pub fn mime(&self) -> &str {
        &self.mime
    }

    pub fn data_url(&self) -> &str {
        &self.data_url
    }

    pub fn shared_data_url(&self) -> std::sync::Arc<String> {
        std::sync::Arc::clone(&self.data_url)
    }

    pub fn into_data_url(self) -> String {
        std::sync::Arc::unwrap_or_clone(self.data_url)
    }

    /// The base64 data after the data URL's prefix.
    pub fn base64_data(&self) -> &str {
        let prefix = "data:;base64,".len() + self.mime.len();
        &self.data_url[prefix..]
    }

    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub fn is_supported_tool_result(&self) -> bool {
        supports_tool_attachment_mime(self.modality, &self.mime)
    }
}

fn is_false(v: &bool) -> bool {
    !v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    call_type: AlwaysFunction,
    pub function: FunctionCall,
}

impl ToolCall {
    pub fn new(id: String, function: FunctionCall) -> Self {
        Self {
            id,
            call_type: AlwaysFunction,
            function,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    #[serde(deserialize_with = "deserialize_arguments")]
    pub arguments: String,
}

/// Accept `arguments` as either a JSON string or a JSON object.
/// OpenAI returns a stringified JSON object, but llama.cpp and some other
/// backends return a raw JSON object. Normalize to a string in both cases.
fn deserialize_arguments<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => Ok(s),
        other => Ok(other.to_string()),
    }
}

/// Serde helper: always serializes as "function".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AlwaysFunction;

impl Serialize for AlwaysFunction {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("function")
    }
}

impl<'de> Deserialize<'de> for AlwaysFunction {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = String::deserialize(d)?;
        if v == "function" {
            Ok(AlwaysFunction)
        } else {
            Err(serde::de::Error::custom(format!(
                "expected \"function\", got \"{v}\""
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- Message constructors ----

    #[test]
    fn assistant_constructor_threads_optional_fields() {
        let m = Message::assistant(
            Some(Content::text("hi")),
            Some("reasoning".into()),
            Some(vec![ToolCall::new(
                "id".into(),
                FunctionCall {
                    name: "f".into(),
                    arguments: "{}".into(),
                },
            )]),
        );
        assert_eq!(m.role, Role::Assistant);
        assert_eq!(m.reasoning_content.as_deref(), Some("reasoning"));
        assert_eq!(m.tool_calls.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn tool_constructor_sets_call_id_and_error_flag() {
        let m = Message::tool("call-1".into(), "out", true);
        assert_eq!(m.role, Role::Tool);
        assert_eq!(m.tool_call_id.as_deref(), Some("call-1"));
        assert!(m.is_error);
    }

    // ---- Message serialization ----

    #[test]
    fn message_skips_none_and_default_fields_on_serialize() {
        let m = Message::system("hi");
        let v = serde_json::to_value(&m).unwrap();
        assert!(v.get("tool_calls").is_none());
        assert!(v.get("tool_call_id").is_none());
        assert!(v.get("reasoning_content").is_none());
        assert!(v.get("is_error").is_none());
    }

    #[test]
    fn message_serializes_is_error_only_when_true() {
        let mut m = Message::tool("c".into(), "out", true);
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["is_error"], json!(true));
        m.is_error = false;
        let v2 = serde_json::to_value(&m).unwrap();
        assert!(v2.get("is_error").is_none());
    }

    #[test]
    fn message_deserialize_defaults_missing_is_error_to_false() {
        let m: Message = serde_json::from_value(json!({
            "role": "tool",
            "content": "x",
            "tool_call_id": "c"
        }))
        .unwrap();
        assert!(!m.is_error);
    }

    // ---- Role ----

    #[test]
    fn role_serializes_as_lowercase() {
        assert_eq!(
            serde_json::to_value(Role::Assistant).unwrap(),
            json!("assistant")
        );
        assert_eq!(serde_json::to_value(Role::Tool).unwrap(), json!("tool"));
    }

    // ---- ToolCall ----

    #[test]
    fn tool_call_new_pins_type_to_function() {
        let tc = ToolCall::new(
            "id-1".into(),
            FunctionCall {
                name: "f".into(),
                arguments: "{}".into(),
            },
        );
        let v = serde_json::to_value(&tc).unwrap();
        assert_eq!(v["type"], json!("function"));
        assert_eq!(v["id"], json!("id-1"));
    }

    #[test]
    fn tool_call_deserialize_rejects_non_function_type() {
        let r: Result<ToolCall, _> = serde_json::from_value(json!({
            "id": "x",
            "type": "code_interpreter",
            "function": {"name": "f", "arguments": "{}"}
        }));
        assert!(r.is_err());
    }

    // ---- FunctionCall.arguments deserialize ----

    #[test]
    fn function_call_arguments_accepts_string() {
        let fc: FunctionCall =
            serde_json::from_value(json!({"name": "f", "arguments": "{\"a\":1}"})).unwrap();
        assert_eq!(fc.arguments, "{\"a\":1}");
    }

    #[test]
    fn function_call_arguments_accepts_object_and_stringifies() {
        let fc: FunctionCall =
            serde_json::from_value(json!({"name": "f", "arguments": {"a": 1}})).unwrap();
        let v: serde_json::Value = serde_json::from_str(&fc.arguments).unwrap();
        assert_eq!(v["a"], json!(1));
    }

    #[test]
    fn function_call_arguments_accepts_null_as_stringified_null() {
        let fc: FunctionCall =
            serde_json::from_value(json!({"name": "f", "arguments": null})).unwrap();
        assert_eq!(fc.arguments, "null");
    }

    // ---- ToolOutcome ----

    #[test]
    fn tool_outcome_metadata_field_skipped_when_none() {
        let o = ToolOutcome {
            content: "x".into(),
            is_error: false,
            metadata: None,
            display_content: Vec::new(),
            attachments: Vec::new(),
        };
        let v = serde_json::to_value(&o).unwrap();
        assert!(v.get("metadata").is_none());
    }

    #[test]
    fn tool_attachment_requires_a_data_url_of_its_mime_type() {
        let attachment = ToolAttachment::new(
            ToolAttachmentModality::Image,
            "image/png",
            "data:image/png;base64,aW1hZ2U=".into(),
            Some("image.png".into()),
        )
        .unwrap();
        assert_eq!(attachment.base64_data(), "aW1hZ2U=");
        assert_eq!(attachment.label(), Some("image.png"));

        let wrong_type = ToolAttachment::new(
            ToolAttachmentModality::Image,
            "image/png",
            "data:image/jpeg;base64,aW1hZ2U=".into(),
            None,
        );
        assert_eq!(
            wrong_type.unwrap_err().to_string(),
            "tool attachment data URL must start with `data:image/png;base64,`"
        );
        let saved = json!({"modality": "image", "mime": "image/png", "data_url": "not-a-data-url"});
        assert!(serde_json::from_value::<ToolAttachment>(saved).is_err());
    }

    #[test]
    fn tool_outcome_display_content_round_trips_and_clones_share_payloads() {
        let outcome =
            ToolOutcome::new("edited file".into(), false, Some(json!({ "path": "a.rs" })))
                .with_display_content(vec![ToolDisplayContent::new(
                    "new_content",
                    "large payload".repeat(1_024),
                )]);
        let cloned = outcome.clone();
        assert!(std::sync::Arc::ptr_eq(
            &outcome.display_content[0].content,
            &cloned.display_content[0].content
        ));

        let encoded = serde_json::to_string(&outcome).unwrap();
        let decoded: ToolOutcome = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, outcome);
    }

    #[test]
    fn historical_edit_payloads_are_promoted_before_metadata_limits() {
        let payload = "x".repeat(TOOL_METADATA_MAX_BYTES * 2);
        let encoded = json!({
            "content": "edited",
            "is_error": false,
            "metadata": {
                "path": "src/lib.rs",
                "old_content": payload,
                "new_content": "after",
            }
        });

        let outcome: ToolOutcome = serde_json::from_value(encoded).unwrap();
        assert_eq!(outcome.metadata, Some(json!({ "path": "src/lib.rs" })));
        assert_eq!(outcome.display_content.len(), 2);
        assert_eq!(
            outcome.display_content[0].content.len(),
            TOOL_METADATA_MAX_BYTES * 2
        );
    }

    #[test]
    fn historical_notebook_payloads_are_promoted_before_metadata_limits() {
        let outcome: ToolOutcome = serde_json::from_value(json!({
            "content": "edited",
            "is_error": false,
            "metadata": {
                "notebook_path": "analysis.ipynb",
                "old_source": "before",
                "new_source": "after",
            }
        }))
        .unwrap();

        assert_eq!(
            outcome.metadata,
            Some(json!({ "notebook_path": "analysis.ipynb" }))
        );
        assert_eq!(
            outcome
                .display_content
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["old_source", "new_source"]
        );
    }

    #[test]
    fn deserialization_rejects_oversized_generic_metadata() {
        let result = serde_json::from_value::<ToolOutcome>(json!({
            "content": "bad",
            "is_error": false,
            "metadata": { "payload": "x".repeat(TOOL_METADATA_MAX_BYTES + 1) }
        }));
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("tool metadata exceeds"));
    }

    #[test]
    fn tool_outcome_attachments_round_trip_through_serde() {
        let attachment = |mime: &str| {
            ToolAttachment::from_base64(ToolAttachmentModality::Image, mime, "AAAA", None)
        };
        let outcome = ToolOutcome::from_parts(
            "two".into(),
            false,
            None,
            Vec::new(),
            vec![attachment("image/png"), attachment("image/jpeg")],
        );

        let encoded = serde_json::to_value(&outcome).unwrap();
        let decoded: ToolOutcome = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, outcome);
    }

    #[test]
    fn duplicate_display_fields_are_rejected_atomically() {
        let outcome = ToolOutcome::new("ok".into(), false, None).with_display_content(vec![
            ToolDisplayContent::new("body", "one".into()),
            ToolDisplayContent::new("body", "two".into()),
        ]);
        assert!(outcome.is_error);
        assert!(outcome.content.contains("duplicate field `body`"));
        assert!(outcome.display_content.is_empty());
    }
}

pub const TOOL_METADATA_MAX_BYTES: usize = 64 * 1024;
pub const TOOL_METADATA_MAX_NODES: usize = 1_024;
pub const TOOL_METADATA_MAX_DEPTH: usize = 16;
pub const TOOL_METADATA_MAX_KEY_BYTES: usize = 256;
pub const TOOL_DISPLAY_CONTENT_MAX_FIELDS: usize = 16;
pub const TOOL_DISPLAY_CONTENT_MAX_NAME_BYTES: usize = 128;
pub const TOOL_DISPLAY_METADATA_FIELDS: [&str; 4] =
    ["old_content", "new_content", "old_source", "new_source"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolResultValidationError {
    MetadataTooLarge,
    MetadataTooManyNodes,
    MetadataTooDeep,
    MetadataKeyTooLong,
    TooManyDisplayFields,
    EmptyDisplayFieldName,
    DisplayFieldNameTooLong,
    DuplicateDisplayFieldName(String),
}

impl std::fmt::Display for ToolResultValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MetadataTooLarge => write!(
                f,
                "tool metadata exceeds the {TOOL_METADATA_MAX_BYTES}-byte limit"
            ),
            Self::MetadataTooManyNodes => write!(
                f,
                "tool metadata exceeds the {TOOL_METADATA_MAX_NODES}-node limit"
            ),
            Self::MetadataTooDeep => write!(
                f,
                "tool metadata exceeds the {TOOL_METADATA_MAX_DEPTH}-level depth limit"
            ),
            Self::MetadataKeyTooLong => write!(
                f,
                "tool metadata key exceeds the {TOOL_METADATA_MAX_KEY_BYTES}-byte limit"
            ),
            Self::TooManyDisplayFields => write!(
                f,
                "tool display content exceeds the {TOOL_DISPLAY_CONTENT_MAX_FIELDS}-field limit"
            ),
            Self::EmptyDisplayFieldName => write!(f, "tool display content has an empty field name"),
            Self::DisplayFieldNameTooLong => write!(
                f,
                "tool display field name exceeds the {TOOL_DISPLAY_CONTENT_MAX_NAME_BYTES}-byte limit"
            ),
            Self::DuplicateDisplayFieldName(name) => {
                write!(f, "tool display content contains duplicate field `{name}`")
            }
        }
    }
}

impl std::error::Error for ToolResultValidationError {}

#[derive(Default)]
struct ToolMetadataMeasure {
    bytes: usize,
    nodes: usize,
}

impl ToolMetadataMeasure {
    fn visit(
        &mut self,
        value: &serde_json::Value,
        depth: usize,
    ) -> Result<(), ToolResultValidationError> {
        if depth > TOOL_METADATA_MAX_DEPTH {
            return Err(ToolResultValidationError::MetadataTooDeep);
        }
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > TOOL_METADATA_MAX_NODES {
            return Err(ToolResultValidationError::MetadataTooManyNodes);
        }
        match value {
            serde_json::Value::Null => {}
            serde_json::Value::Bool(_) => self.add_bytes(1)?,
            serde_json::Value::Number(_) => self.add_bytes(std::mem::size_of::<f64>())?,
            serde_json::Value::String(value) => self.add_bytes(value.len())?,
            serde_json::Value::Array(values) => {
                for value in values {
                    self.visit(value, depth.saturating_add(1))?;
                }
            }
            serde_json::Value::Object(values) => {
                for (key, value) in values {
                    if key.len() > TOOL_METADATA_MAX_KEY_BYTES {
                        return Err(ToolResultValidationError::MetadataKeyTooLong);
                    }
                    self.add_bytes(key.len())?;
                    self.visit(value, depth.saturating_add(1))?;
                }
            }
        }
        Ok(())
    }

    fn add_bytes(&mut self, bytes: usize) -> Result<(), ToolResultValidationError> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > TOOL_METADATA_MAX_BYTES {
            return Err(ToolResultValidationError::MetadataTooLarge);
        }
        Ok(())
    }
}

pub fn validate_tool_metadata(
    metadata: &serde_json::Value,
) -> Result<(), ToolResultValidationError> {
    ToolMetadataMeasure::default().visit(metadata, 0)
}

pub fn validate_tool_display_field_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), ToolResultValidationError> {
    let mut unique = std::collections::HashSet::new();
    for name in names {
        if unique.len() >= TOOL_DISPLAY_CONTENT_MAX_FIELDS {
            return Err(ToolResultValidationError::TooManyDisplayFields);
        }
        if name.is_empty() {
            return Err(ToolResultValidationError::EmptyDisplayFieldName);
        }
        if name.len() > TOOL_DISPLAY_CONTENT_MAX_NAME_BYTES {
            return Err(ToolResultValidationError::DisplayFieldNameTooLong);
        }
        if !unique.insert(name) {
            return Err(ToolResultValidationError::DuplicateDisplayFieldName(
                name.to_owned(),
            ));
        }
    }
    Ok(())
}

pub fn validate_tool_display_content(
    display_content: &[ToolDisplayContent],
) -> Result<(), ToolResultValidationError> {
    validate_tool_display_field_names(display_content.iter().map(|field| field.name.as_str()))
}

pub fn json_value_dynamic_retained_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => 0,
        serde_json::Value::String(value) => value.capacity(),
        serde_json::Value::Array(values) => values
            .capacity()
            .saturating_mul(std::mem::size_of::<serde_json::Value>())
            .saturating_add(
                values
                    .iter()
                    .map(json_value_dynamic_retained_bytes)
                    .sum::<usize>(),
            ),
        serde_json::Value::Object(values) => values
            .len()
            .saturating_mul(
                std::mem::size_of::<(String, serde_json::Value)>()
                    .saturating_add(2 * std::mem::size_of::<usize>()),
            )
            .saturating_add(
                values
                    .iter()
                    .map(|(key, value)| {
                        key.capacity()
                            .saturating_add(json_value_dynamic_retained_bytes(value))
                    })
                    .sum::<usize>(),
            ),
    }
}

pub fn json_value_retained_bytes(value: &serde_json::Value) -> usize {
    std::mem::size_of::<serde_json::Value>()
        .saturating_add(json_value_dynamic_retained_bytes(value))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDisplayContent {
    pub name: String,
    #[serde(with = "arc_string")]
    pub content: std::sync::Arc<String>,
}

impl ToolDisplayContent {
    pub fn new(name: impl Into<String>, content: String) -> Self {
        Self {
            name: name.into(),
            content: std::sync::Arc::new(content),
        }
    }
}

mod arc_string {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S>(value: &Arc<String>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value.as_str().serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Arc::new)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// Small machine-readable display data. Payload-sized values are promoted to
    /// `display_content` before this value is validated and retained.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub metadata: Option<serde_json::Value>,
    /// Large, structured content retained for transcript presentation without passing it through
    /// generic JSON metadata. Clones share payload allocations across history and UI events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_content: Vec<ToolDisplayContent>,
    /// Model-facing attachments captured while the tool result is produced.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub attachments: Vec<ToolAttachment>,
}

#[derive(Deserialize)]
struct RawToolOutcome {
    content: String,
    is_error: bool,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
    #[serde(default)]
    display_content: Vec<ToolDisplayContent>,
    #[serde(default)]
    attachments: Vec<ToolAttachment>,
}

impl<'de> Deserialize<'de> for ToolOutcome {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawToolOutcome::deserialize(deserializer)?;
        Self::try_from_parts(
            raw.content,
            raw.is_error,
            raw.metadata,
            raw.display_content,
            raw.attachments,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl ToolOutcome {
    /// A successful result whose text the model reads.
    pub fn ok(content: impl Into<String>) -> Self {
        Self::new(content.into(), false, None)
    }

    /// A failed result whose text tells the model what went wrong.
    pub fn error(content: impl Into<String>) -> Self {
        Self::new(content.into(), true, None)
    }

    pub fn new(content: String, is_error: bool, metadata: Option<serde_json::Value>) -> Self {
        Self::from_parts(content, is_error, metadata, Vec::new(), Vec::new())
    }

    pub fn from_parts(
        content: String,
        is_error: bool,
        metadata: Option<serde_json::Value>,
        display_content: Vec<ToolDisplayContent>,
        attachments: Vec<ToolAttachment>,
    ) -> Self {
        Self::try_from_parts(content, is_error, metadata, display_content, attachments)
            .unwrap_or_else(Self::rejected)
    }

    pub fn try_from_parts(
        content: String,
        is_error: bool,
        mut metadata: Option<serde_json::Value>,
        mut display_content: Vec<ToolDisplayContent>,
        attachments: Vec<ToolAttachment>,
    ) -> Result<Self, ToolResultValidationError> {
        promote_retained_metadata(&mut metadata, &mut display_content);
        if let Some(metadata) = metadata.as_ref() {
            validate_tool_metadata(metadata)?;
        }
        validate_tool_display_content(&display_content)?;
        Ok(Self {
            content,
            is_error,
            metadata,
            display_content,
            attachments,
        })
    }

    pub fn with_display_content(mut self, display_content: Vec<ToolDisplayContent>) -> Self {
        self.display_content = display_content;
        validate_tool_display_content(&self.display_content)
            .map(|()| self)
            .unwrap_or_else(Self::rejected)
    }

    fn rejected(error: ToolResultValidationError) -> Self {
        Self {
            content: format!("tool result rejected: {error}"),
            is_error: true,
            metadata: None,
            display_content: Vec::new(),
            attachments: Vec::new(),
        }
    }
}

fn promote_retained_metadata(
    metadata: &mut Option<serde_json::Value>,
    display_content: &mut Vec<ToolDisplayContent>,
) {
    let Some(object) = metadata.as_mut().and_then(serde_json::Value::as_object_mut) else {
        return;
    };
    for name in TOOL_DISPLAY_METADATA_FIELDS {
        if !object.get(name).is_some_and(serde_json::Value::is_string) {
            continue;
        }
        let Some(serde_json::Value::String(content)) = object.remove(name) else {
            unreachable!("checked string metadata value");
        };
        if display_content.iter().any(|field| field.name == name) {
            continue;
        }
        display_content.push(ToolDisplayContent::new(name, content));
    }
}
