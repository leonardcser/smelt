//! Generated conversations and tool lists for the provider request targets.
//!
//! A [`History`] is a sequence of turns shaped like real sessions: system
//! prompts first, then user input (plain text, multi-part content with
//! images, or a `/mode` note), rounds of assistant tool calls answered by
//! tool results with attachments, and an optional final answer. Assistant
//! messages carry reasoning in each provider's replay format, and Chat
//! Completions reasoning names an origin that matches the request or differs
//! from it in provider, endpoint or model.

use crate::arb;
use arbitrary::{Arbitrary, Unstructured};
use protocol::{
    mode_change_note, AgentMode, Content, ContentPart, FunctionCall, Message, ReasoningBlock,
    ToolAttachment, ToolAttachmentModality, ToolCall,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smelt_llm::{FunctionSchema, ToolDefinition};
use std::collections::BTreeSet;

const MAX_SYSTEM: usize = 3;
const MAX_TURNS: usize = 6;
const MAX_ROUNDS: usize = 3;
const MAX_CALLS: usize = 3;
const MAX_PARTS: usize = 4;
const MAX_ATTACHMENTS: usize = 2;
const MAX_TOOLS: usize = 6;
const MAX_JSON_ITEMS: usize = 4;

pub const TOOL_NAMES: &[&str] = &[
    "read", "write", "edit", "grep", "glob", "ls", "bash", "fetch", "spawn",
];
const MODE_NAMES: &[&str] = &["read", "plan", "write", "yolo"];
const IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];
const REASONING_FIELDS: &[&str] = &["reasoning_content", "reasoning", "reasoning_text", "other"];

fn text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    arb::text(u, 6)
}

fn opt_text(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    Ok(if u.arbitrary()? { Some(text(u)?) } else { None })
}

fn small<'a, T: Arbitrary<'a>>(u: &mut Unstructured<'a>, max: usize) -> arbitrary::Result<Vec<T>> {
    let len = u.int_in_range(0..=max)?;
    (0..len).map(|_| T::arbitrary(u)).collect()
}

/// One tool definition with a small valid parameter schema.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: u8,
    #[arbitrary(with = text)]
    pub description: String,
    pub params: Vec<(u8, bool)>,
}

impl Tool {
    fn build(&self) -> ToolDefinition {
        let types = ["string", "integer", "boolean", "array", "object"];
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for (index, (kind, is_required)) in self.params.iter().take(MAX_JSON_ITEMS).enumerate() {
            let key = format!("p{index}");
            properties.insert(
                key.clone(),
                json!({"type": types[usize::from(*kind) % types.len()]}),
            );
            if *is_required {
                required.push(key);
            }
        }
        ToolDefinition::new(FunctionSchema {
            name: TOOL_NAMES[usize::from(self.name) % TOOL_NAMES.len()].to_string(),
            description: self.description.clone(),
            parameters: json!({"type": "object", "properties": properties, "required": required}),
        })
    }
}

/// Tool definitions in registration order, first of each name kept.
pub fn tools(tools: &[Tool]) -> Vec<ToolDefinition> {
    let mut seen = BTreeSet::new();
    tools
        .iter()
        .map(Tool::build)
        .filter(|tool| seen.insert(tool.function.name.clone()))
        .take(MAX_TOOLS)
        .collect()
}

/// A JSON value for tool arguments. Integers only, so the input itself
/// survives a JSON round trip.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i32),
    Str(#[arbitrary(with = text)] String),
    Arr(Vec<Json>),
    Obj(Vec<(u8, Json)>),
}

impl Json {
    pub fn to_value(&self, depth: usize) -> Value {
        match self {
            Json::Null => Value::Null,
            Json::Bool(value) => json!(value),
            Json::Int(value) => json!(value),
            Json::Str(value) => json!(value),
            Json::Arr(_) | Json::Obj(_) if depth == 0 => Value::Null,
            Json::Arr(items) => items
                .iter()
                .take(MAX_JSON_ITEMS)
                .map(|item| item.to_value(depth - 1))
                .collect(),
            Json::Obj(entries) => object(entries, depth - 1),
        }
    }
}

fn object(entries: &[(u8, Json)], depth: usize) -> Value {
    let map: serde_json::Map<String, Value> = entries
        .iter()
        .take(MAX_JSON_ITEMS)
        .map(|(key, value)| (format!("k{key}"), value.to_value(depth)))
        .collect();
    Value::Object(map)
}

/// Tool-call arguments: a JSON object, or text that is not valid JSON.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub enum Args {
    Object(Vec<(u8, Json)>),
    Invalid(#[arbitrary(with = text)] String),
}

impl Args {
    pub fn encode(&self) -> String {
        match self {
            Args::Object(entries) => object(entries, 3).to_string(),
            Args::Invalid(text) => format!("{{\"unterminated\": {}", json!(text)),
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub mime: u8,
    pub data: Vec<u8>,
    #[arbitrary(with = opt_text)]
    pub label: Option<String>,
}

impl Image {
    fn mime(&self) -> &'static str {
        IMAGE_MIMES[usize::from(self.mime) % IMAGE_MIMES.len()]
    }

    fn base64(&self) -> String {
        let hex: String = self
            .data
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("img{hex}")
    }

    fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime(), self.base64())
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub enum Part {
    Text(#[arbitrary(with = text)] String),
    Image(Image),
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub enum UserInput {
    Text(#[arbitrary(with = text)] String),
    Parts(Vec<Part>),
    ModeNote(u8),
}

impl UserInput {
    pub fn message(&self) -> Message {
        match self {
            UserInput::Text(text) => Message::user(Content::text(text.clone())),
            UserInput::Parts(parts) => Message::user(Content::Parts(
                parts
                    .iter()
                    .take(MAX_PARTS)
                    .map(|part| match part {
                        Part::Text(text) => ContentPart::Text { text: text.clone() },
                        Part::Image(image) => ContentPart::ImageUrl {
                            url: image.data_url(),
                            label: image.label.clone(),
                        },
                    })
                    .collect(),
            )),
            UserInput::ModeNote(mode) => {
                let mode = AgentMode::parse(MODE_NAMES[usize::from(*mode) % MODE_NAMES.len()])
                    .expect("known mode");
                Message::user(Content::text(mode_change_note(&format!(
                    "now in {} mode.",
                    mode.as_str()
                ))))
            }
        }
    }
}

/// A tool-result attachment: an image or a PDF.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub pdf: bool,
    pub image: Image,
}

impl Attachment {
    fn build(&self) -> ToolAttachment {
        let (modality, mime) = if self.pdf {
            (ToolAttachmentModality::Pdf, "application/pdf")
        } else {
            (ToolAttachmentModality::Image, self.image.mime())
        };
        ToolAttachment::from_base64(
            modality,
            mime,
            &self.image.base64(),
            self.image.label.clone(),
        )
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    #[arbitrary(with = text)]
    pub text: String,
    pub is_error: bool,
    pub attachments: Vec<Attachment>,
    /// Attach internal metadata that must never reach a provider.
    pub metadata: bool,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    pub tool: u8,
    pub args: Args,
    pub output: ToolOutput,
}

/// Which request a Chat Completions reasoning block was produced for.
#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Origin {
    Same,
    OtherProvider,
    OtherEndpoint,
    OtherModel,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub enum Reasoning {
    Thinking {
        #[arbitrary(with = text)]
        text: String,
        #[arbitrary(with = text)]
        signature: String,
    },
    Redacted {
        #[arbitrary(with = text)]
        data: String,
    },
    Responses {
        #[arbitrary(with = text)]
        summary: String,
        #[arbitrary(with = text)]
        encrypted: String,
    },
    Chat {
        field: u8,
        #[arbitrary(with = text)]
        text: String,
        origin: Origin,
    },
}

/// The origins Chat Completions reasoning can name, as the request being
/// built and its variants report them.
pub struct Origins {
    pub same: Value,
    pub other_provider: Value,
    pub other_endpoint: Value,
    pub other_model: Value,
}

impl Origins {
    fn get(&self, origin: Origin) -> &Value {
        match origin {
            Origin::Same => &self.same,
            Origin::OtherProvider => &self.other_provider,
            Origin::OtherEndpoint => &self.other_endpoint,
            Origin::OtherModel => &self.other_model,
        }
    }
}

impl Reasoning {
    fn apply(&self, message: &mut Message, origins: &Origins) {
        let (text, block) = match self {
            Reasoning::Thinking { text, signature } => (
                text.clone(),
                ReasoningBlock {
                    provider: ReasoningBlock::ANTHROPIC.into(),
                    data: json!({"type": "thinking", "thinking": text, "signature": signature}),
                },
            ),
            Reasoning::Redacted { data } => (
                String::new(),
                ReasoningBlock {
                    provider: ReasoningBlock::ANTHROPIC.into(),
                    data: json!({"type": "redacted_thinking", "data": data}),
                },
            ),
            Reasoning::Responses { summary, encrypted } => (
                summary.clone(),
                ReasoningBlock {
                    provider: ReasoningBlock::OPENAI_RESPONSES.into(),
                    data: json!({
                        "type": "reasoning",
                        "id": "rs_replayed",
                        "summary": [{"type": "summary_text", "text": summary}],
                        "encrypted_content": encrypted,
                    }),
                },
            ),
            Reasoning::Chat {
                field,
                text,
                origin,
            } => (
                text.clone(),
                ReasoningBlock {
                    provider: ReasoningBlock::CHAT_COMPLETIONS.into(),
                    data: json!({
                        "field": REASONING_FIELDS[usize::from(*field) % REASONING_FIELDS.len()],
                        "origin": origins.get(*origin),
                    }),
                },
            ),
        };
        message.reasoning_content = Some(text);
        message.reasoning_details = Some(vec![block]);
    }
}

/// One assistant message with tool calls, answered by one tool result each.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Round {
    pub reasoning: Option<Reasoning>,
    #[arbitrary(with = opt_text)]
    pub text: Option<String>,
    pub calls: Vec<Call>,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub reasoning: Option<Reasoning>,
    #[arbitrary(with = text)]
    pub text: String,
}

impl Answer {
    pub fn message(&self, origins: &Origins) -> Message {
        let mut message = Message::assistant(Some(Content::text(self.text.clone())), None, None);
        if let Some(reasoning) = &self.reasoning {
            reasoning.apply(&mut message, origins);
        }
        message
    }
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub user: UserInput,
    pub rounds: Vec<Round>,
    pub answer: Option<Answer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct History {
    pub system: Vec<String>,
    pub turns: Vec<Turn>,
}

impl<'a> Arbitrary<'a> for History {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let system = (0..u.int_in_range(0..=MAX_SYSTEM)?)
            .map(|_| text(u))
            .collect::<arbitrary::Result<_>>()?;
        Ok(History {
            system,
            turns: small(u, MAX_TURNS)?,
        })
    }
}

impl History {
    /// The provider messages, with Chat Completions reasoning naming
    /// `origins`. Tool-call ids are unique across the history.
    pub fn messages(&self, origins: &Origins) -> Vec<Message> {
        let mut messages: Vec<Message> = self
            .system
            .iter()
            .take(MAX_SYSTEM)
            .map(|text| Message::system(text.clone()))
            .collect();
        for (turn_index, turn) in self.turns.iter().take(MAX_TURNS).enumerate() {
            messages.push(turn.user.message());
            for (round_index, round) in turn.rounds.iter().take(MAX_ROUNDS).enumerate() {
                let id_prefix = format!("call_{turn_index}_{round_index}");
                messages.extend(round.messages(&id_prefix, origins));
            }
            if let Some(answer) = &turn.answer {
                messages.push(answer.message(origins));
            }
        }
        messages
    }
}

impl Round {
    /// The assistant message and its tool results. A round without calls
    /// is an assistant message alone.
    pub fn messages(&self, id_prefix: &str, origins: &Origins) -> Vec<Message> {
        let calls: Vec<&Call> = self.calls.iter().take(MAX_CALLS).collect();
        let tool_calls: Vec<ToolCall> = calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                ToolCall::new(
                    format!("{id_prefix}_{index}"),
                    FunctionCall {
                        name: TOOL_NAMES[usize::from(call.tool) % TOOL_NAMES.len()].into(),
                        arguments: call.args.encode(),
                    },
                )
            })
            .collect();
        let mut assistant = Message::assistant(
            self.text.clone().map(Content::text),
            None,
            (!tool_calls.is_empty()).then(|| tool_calls.clone()),
        );
        if let Some(reasoning) = &self.reasoning {
            reasoning.apply(&mut assistant, origins);
        }
        let mut messages = vec![assistant];
        for (call, tool_call) in calls.iter().zip(&tool_calls) {
            let output = &call.output;
            let metadata = output.metadata.then(|| json!({"internal": "metadata"}));
            messages.push(
                Message::tool_with_metadata(
                    tool_call.id.clone(),
                    output.text.clone(),
                    output.is_error,
                    metadata,
                )
                .with_attachments(
                    output
                        .attachments
                        .iter()
                        .take(MAX_ATTACHMENTS)
                        .map(Attachment::build)
                        .collect(),
                ),
            );
        }
        messages
    }
}
