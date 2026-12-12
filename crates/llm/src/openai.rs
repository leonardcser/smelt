use crate::error::classify_openai_stream_error;
use crate::sse;
use crate::{
    non_empty, non_empty_blocks,
    tool::{tool_result_media, ToolResultMedia},
    unix_now, CancellationToken, CompletedReasoningPart, Ending, ModelConfig, ParsedResponse,
    ProviderError, ProviderStreamEvent, ReasoningStreamEvent, ToolCallStreamEvent, ToolDefinition,
};
use protocol::{
    FunctionCall, Message, ReasoningBlock, ReasoningEffort, ReasoningKind, Role, TokenUsage,
    ToolAttachmentModality, ToolCall,
};
use std::collections::HashMap;

fn add_tokens(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// OpenAI reports total input tokens (including cached). Keep non-cached
/// input for pricing, but preserve total/context tokens for context-window
/// accounting.
fn parse_usage(u: &serde_json::Value) -> TokenUsage {
    let total_input = u["input_tokens"].as_u64().map(|n| n as u32);
    let cached = u["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .map(|n| n as u32);
    let output = u["output_tokens"].as_u64().map(|n| n as u32);
    let total = u["total_tokens"].as_u64().map(|n| n as u32);
    TokenUsage {
        context_tokens: total.or_else(|| add_tokens(total_input, output)),
        prompt_tokens: match (total_input, cached) {
            (Some(t), Some(c)) => Some(t.saturating_sub(c)),
            (t, _) => t,
        },
        completion_tokens: output,
        cache_read_tokens: cached,
        cache_write_tokens: None,
        reasoning_tokens: u["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .map(|n| n as u32),
    }
}

fn reasoning_item_without_id(data: &serde_json::Value) -> serde_json::Value {
    let mut out = data.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("id");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserMessageShape {
    Shorthand,
    TaggedInput,
}

fn input_content_items(content: Option<&protocol::Content>) -> Vec<serde_json::Value> {
    match content {
        Some(protocol::Content::Text(text)) => {
            vec![serde_json::json!({"type": "input_text", "text": text})]
        }
        Some(protocol::Content::Parts(parts)) => parts
            .iter()
            .map(|p| match p {
                protocol::ContentPart::Text { text } => {
                    serde_json::json!({"type": "input_text", "text": text})
                }
                protocol::ContentPart::ImageUrl { url, .. } => {
                    serde_json::json!({"type": "input_image", "image_url": url})
                }
            })
            .collect(),
        None => vec![serde_json::json!({"type": "input_text", "text": ""})],
    }
}

fn shorthand_user_content(content: Option<&protocol::Content>) -> serde_json::Value {
    match content {
        Some(protocol::Content::Text(text)) => serde_json::json!(text),
        Some(protocol::Content::Parts(_)) => serde_json::json!(input_content_items(content)),
        None => serde_json::json!(""),
    }
}

/// Function call outputs take images.
const TOOL_RESULT_MODALITIES: &[ToolAttachmentModality] = &[ToolAttachmentModality::Image];

fn tool_result_output(message: &Message, config: &ModelConfig) -> serde_json::Value {
    let ToolResultMedia { text, attachments } =
        tool_result_media(message, config, TOOL_RESULT_MODALITIES);
    if attachments.is_empty() {
        return serde_json::Value::String(text);
    }
    let mut items = vec![serde_json::json!({"type": "input_text", "text": text})];
    items.extend(attachments.into_iter().map(|image| {
        serde_json::json!({
            "type": "input_image",
            "image_url": image.into_data_url(),
            "detail": "high",
        })
    }));
    serde_json::Value::Array(items)
}

pub fn build_body(
    messages: &[Message],
    tools: &[ToolDefinition],
    model: &str,
    effort: ReasoningEffort,
    config: &ModelConfig,
) -> serde_json::Value {
    build_body_with_user_shape(
        messages,
        tools,
        model,
        effort,
        config,
        UserMessageShape::Shorthand,
    )
}

pub fn build_codex_body(
    messages: &[Message],
    tools: &[ToolDefinition],
    model: &str,
    effort: ReasoningEffort,
    config: &ModelConfig,
) -> serde_json::Value {
    let mut body = build_body_with_user_shape(
        messages,
        tools,
        model,
        effort,
        config,
        UserMessageShape::TaggedInput,
    );
    body["store"] = serde_json::json!(false);
    if let Some(obj) = body.as_object_mut() {
        obj.remove("temperature");
        obj.remove("top_p");
        obj.remove("max_output_tokens");
    }
    body
}

fn build_body_with_user_shape(
    messages: &[Message],
    tools: &[ToolDefinition],
    model: &str,
    effort: ReasoningEffort,
    config: &ModelConfig,
    user_shape: UserMessageShape,
) -> serde_json::Value {
    let mut instructions = String::new();
    let mut input = Vec::new();
    for m in messages {
        match m.role {
            Role::System => {
                let text = m.content.as_ref().map(|c| c.as_text()).unwrap_or_default();
                if !instructions.is_empty() {
                    instructions.push('\n');
                }
                instructions.push_str(text);
            }
            Role::User => match user_shape {
                UserMessageShape::Shorthand => {
                    input.push(serde_json::json!({
                        "role": "user",
                        "content": shorthand_user_content(m.content.as_ref()),
                    }));
                }
                UserMessageShape::TaggedInput => {
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": "user",
                        "content": input_content_items(m.content.as_ref()),
                    }));
                }
            },
            Role::Assistant => {
                // Reasoning items must appear *before* the message and
                // function_call items they preceded in the original
                // response, so the server can link them up by id.
                if let Some(blocks) = &m.reasoning_details {
                    for block in blocks {
                        if block.provider == ReasoningBlock::OPENAI_RESPONSES {
                            input.push(reasoning_item_without_id(&block.data));
                        }
                    }
                }
                if let Some(content) = &m.content {
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": content.as_text()}],
                    }));
                }
                if let Some(tcs) = &m.tool_calls {
                    for tc in tcs {
                        let args =
                            if serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                                .is_ok()
                            {
                                &tc.function.arguments
                            } else {
                                "{}"
                            };
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.function.name,
                            "arguments": args,
                        }));
                    }
                }
            }
            Role::Tool => {
                let output = tool_result_output(m, config);
                let call_id = match &m.tool_call_id {
                    Some(id) if !id.is_empty() => id.as_str(),
                    _ => "missing_call_id",
                };
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
        }
    }

    let api_tools: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "name": t.function.name,
                "description": t.function.description,
                "parameters": t.function.parameters,
            })
        })
        .collect();

    let mut body = serde_json::json!({ "model": model, "instructions": instructions });
    body["input"] = serde_json::Value::Array(input);

    if !api_tools.is_empty() {
        body["tools"] = serde_json::Value::Array(api_tools);
    }
    if let Some(v) = config.temperature {
        body["temperature"] = serde_json::json!(v);
    }
    if let Some(v) = config.top_p {
        body["top_p"] = serde_json::json!(v);
    }
    if effort != ReasoningEffort::Off {
        body["reasoning"] = serde_json::json!({
            "effort": effort.label(),
            "summary": "auto",
        });
        // Ask the server to return encrypted reasoning so we can replay it
        // on subsequent turns without keeping a `previous_response_id` -
        // stateless rounds with full history match smelt's design.
        body["include"] = serde_json::json!(["reasoning.encrypted_content"]);
    }
    if let Some(v) = config.max_tokens {
        body["max_output_tokens"] = serde_json::json!(v);
    }

    body
}

pub fn parse_response(data: &serde_json::Value) -> Result<ParsedResponse, ProviderError> {
    let output = data["output"]
        .as_array()
        .ok_or_else(|| ProviderError::InvalidResponse("no output in response".into()))?;

    let mut content: Option<String> = None;
    let mut reasoning: Option<String> = None;
    let mut reasoning_parts: Vec<CompletedReasoningPart> = Vec::new();
    let mut reasoning_blocks: Vec<ReasoningBlock> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();

    for item in output {
        match item["type"].as_str() {
            Some("message") => {
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if part["type"].as_str() == Some("output_text") {
                            let text = part["text"].as_str().unwrap_or_default();
                            match &mut content {
                                Some(c) => c.push_str(text),
                                None => content = Some(text.to_string()),
                            }
                        }
                    }
                }
            }
            Some("function_call") => {
                let call_id = item["call_id"].as_str().unwrap_or_default().to_string();
                let name = item["name"].as_str().unwrap_or_default().to_string();
                let arguments = item["arguments"].as_str().unwrap_or_default().to_string();
                tool_calls.push(ToolCall::new(call_id, FunctionCall { name, arguments }));
            }
            Some("reasoning") => {
                let data = reasoning_item_without_id(item);
                let summaries: Vec<&str> = data["summary"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|summary| summary["text"].as_str())
                    .collect();
                let (kind, texts) = if summaries.is_empty() {
                    let content = data["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|part| part["text"].as_str())
                        .collect();
                    (ReasoningKind::Raw, content)
                } else {
                    (ReasoningKind::Summary, summaries)
                };
                if !texts.is_empty() {
                    for text in &texts {
                        reasoning_parts.push(CompletedReasoningPart {
                            kind,
                            content: (*text).to_string(),
                        });
                    }
                    let joined = texts.join("\n");
                    match &mut reasoning {
                        Some(reasoning) => {
                            if !reasoning.is_empty() {
                                reasoning.push('\n');
                            }
                            reasoning.push_str(&joined);
                        }
                        None => reasoning = Some(joined),
                    }
                }
                reasoning_blocks.push(ReasoningBlock {
                    provider: ReasoningBlock::OPENAI_RESPONSES.to_string(),
                    data,
                });
            }
            _ => {}
        }
    }

    let usage = parse_usage(&data["usage"]);
    let incomplete = data["incomplete_details"]["reason"].as_str();
    let ending = incomplete.map_or(Ok(Ending::Complete), incomplete_ending)?;

    Ok(ParsedResponse {
        ending,
        finish_reason: incomplete.map(str::to_owned),
        stop_reason: None,
        system_fingerprint: None,
        content,
        reasoning,
        reasoning_parts,
        reasoning_blocks: non_empty_blocks(reasoning_blocks),
        tool_calls,
        usage,
    })
}

/// Accumulator for one streaming response. Mutated by `apply_sse_event`.
#[derive(Default)]
struct StreamState {
    content: String,
    reasoning: String,
    /// Verbatim reasoning items captured via `response.output_item.done`.
    /// Echoed back on the next turn after normalization; item ids are
    /// omitted because stateless requests do not persist server items.
    reasoning_items: Vec<serde_json::Value>,
    /// Current reasoning output item. Summary-part events may omit `item_id`.
    active_reasoning_item_id: Option<String>,
    /// item ids in provider output order.
    tool_order: Vec<String>,
    /// item_id -> (call_id, name, args)
    tool_calls: HashMap<String, (String, String, String)>,
    usage: TokenUsage,
    error: Option<ProviderError>,
    saw_completed: bool,
    ending: Ending,
    /// Why the response is incomplete, when it is.
    finish_reason: Option<String>,
    invalid_tool_metadata: bool,
}

impl StreamState {
    fn finalize(self) -> Result<ParsedResponse, ProviderError> {
        if let Some(err) = self.error {
            return Err(err);
        }
        if !self.saw_completed && self.ending != Ending::OutputLimit {
            return Err(ProviderError::Stream(
                "stream ended without response.completed".into(),
            ));
        }
        if self.invalid_tool_metadata {
            return Err(ProviderError::MalformedResponse {
                issue: "incomplete tool-call stream metadata".into(),
                finish_reason: self.finish_reason,
                stop_reason: None,
                system_fingerprint: None,
                usage: Box::new(self.usage),
            });
        }
        let mut tool_order = self.tool_order;
        if tool_order.is_empty() {
            tool_order = self.tool_calls.keys().cloned().collect();
            tool_order.sort();
        }
        let tool_calls: Vec<ToolCall> = tool_order
            .into_iter()
            .filter_map(|item_id| self.tool_calls.get(&item_id).cloned())
            .map(|(call_id, name, args)| {
                ToolCall::new(
                    call_id,
                    FunctionCall {
                        name,
                        arguments: args,
                    },
                )
            })
            .collect();
        let reasoning_blocks: Vec<ReasoningBlock> = self
            .reasoning_items
            .into_iter()
            .map(|data| ReasoningBlock {
                provider: ReasoningBlock::OPENAI_RESPONSES.to_string(),
                data: reasoning_item_without_id(&data),
            })
            .collect();
        Ok(ParsedResponse {
            ending: self.ending,
            finish_reason: self.finish_reason,
            stop_reason: None,
            system_fingerprint: None,
            content: non_empty(self.content),
            reasoning: non_empty(self.reasoning),
            reasoning_parts: Vec::new(),
            reasoning_blocks: non_empty_blocks(reasoning_blocks),
            tool_calls,
            usage: self.usage,
        })
    }
}

#[cfg_attr(not(any(test, feature = "fuzz")), allow(dead_code))]
pub fn parse_stream_events<'a>(
    events: impl IntoIterator<Item = &'a serde_json::Value>,
    on_delta: &mut dyn FnMut(ProviderStreamEvent),
) -> Result<ParsedResponse, ProviderError> {
    let mut state = StreamState::default();
    for ev in events {
        crate::error::check_openai_stream_error(ev)?;
        apply_sse_event(&mut state, ev, on_delta, unix_now());
        if let Some(error) = state.error.take() {
            return Err(error);
        }
    }
    state.finalize()
}

/// Apply one SSE event to the accumulator. Pure (modulo the on_delta callback).
fn reasoning_item_id<'a>(state: &'a StreamState, ev: &'a serde_json::Value) -> &'a str {
    ev["item_id"]
        .as_str()
        .or(state.active_reasoning_item_id.as_deref())
        .unwrap_or("reasoning")
}

fn apply_sse_event(
    state: &mut StreamState,
    ev: &serde_json::Value,
    on_delta: &mut dyn FnMut(ProviderStreamEvent),
    now_secs: u64,
) {
    let ev_type = ev["type"].as_str().unwrap_or("");

    match ev_type {
        "response.output_item.added" if ev["item"]["type"].as_str() == Some("reasoning") => {
            state.active_reasoning_item_id = ev["item"]["id"].as_str().map(str::to_string);
        }
        "response.output_item.added" if ev["item"]["type"].as_str() == Some("function_call") => {
            let item = &ev["item"];
            let id = item["id"].as_str().unwrap_or("").to_string();
            if id.is_empty() {
                state.invalid_tool_metadata = true;
                return;
            }
            let call_id = item["call_id"].as_str().unwrap_or("").to_string();
            let name = item["name"].as_str().unwrap_or("").to_string();
            if !state.tool_order.contains(&id) {
                state.tool_order.push(id.clone());
            }
            state
                .tool_calls
                .entry(id.clone())
                .and_modify(|entry| {
                    if entry.0.is_empty() {
                        entry.0 = call_id.clone();
                    }
                    if entry.1.is_empty() {
                        entry.1 = name.clone();
                    }
                })
                .or_insert((call_id, name, String::new()));
            if let Some((call_id, name, _)) = state.tool_calls.get(&id) {
                on_delta(ProviderStreamEvent::ToolCall(
                    ToolCallStreamEvent::Started {
                        stream_id: &id,
                        call_id: (!call_id.is_empty()).then_some(call_id.as_str()),
                        tool_name: (!name.is_empty()).then_some(name.as_str()),
                    },
                ));
            }
        }
        "response.output_item.done" if ev["item"]["type"].as_str() == Some("function_call") => {
            let item = &ev["item"];
            let id = item["id"].as_str().unwrap_or("").to_string();
            if id.is_empty() {
                state.invalid_tool_metadata = true;
                return;
            }
            if !state.tool_order.contains(&id) {
                state.tool_order.push(id.clone());
            }
            let entry = state
                .tool_calls
                .entry(id.clone())
                .or_insert_with(|| (String::new(), String::new(), String::new()));
            // Supplied terminal fields are authoritative, including invalid values.
            // Omitted fields retain their streamed values.
            if let Some(call_id) = item.get("call_id") {
                entry.0 = call_id.as_str().unwrap_or_default().to_string();
            }
            if let Some(name) = item.get("name") {
                entry.1 = name.as_str().unwrap_or_default().to_string();
            }
            if let Some(arguments) = item.get("arguments") {
                entry.2 = arguments.as_str().unwrap_or_default().to_string();
            }
            if !entry.0.is_empty() && !entry.1.is_empty() {
                on_delta(ProviderStreamEvent::ToolCall(
                    ToolCallStreamEvent::Finished {
                        stream_id: &id,
                        call_id: &entry.0,
                        tool_name: &entry.1,
                        arguments: &entry.2,
                    },
                ));
            }
        }
        "response.output_item.done" if ev["item"]["type"].as_str() == Some("reasoning") => {
            // The output-item boundary is authoritative. Summary-text done
            // events are optional, so close any parts still open before a
            // subsequent answer or tool item can be rendered.
            let item_id = ev["item"]["id"]
                .as_str()
                .or(state.active_reasoning_item_id.as_deref())
                .unwrap_or("reasoning");
            on_delta(ProviderStreamEvent::Reasoning(
                ReasoningStreamEvent::ItemFinished { item_id },
            ));
            // Capture the full reasoning item - `id` + `encrypted_content`
            // + `summary` - so it can be echoed back on the next request.
            state.reasoning_items.push(ev["item"].clone());
            state.active_reasoning_item_id = None;
        }
        "response.output_text.delta" => {
            if let Some(text) = ev["delta"].as_str() {
                if !text.is_empty() {
                    state.content.push_str(text);
                    on_delta(ProviderStreamEvent::TextDelta(text));
                }
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(item_id) = ev["item_id"].as_str() {
                if let Some(entry) = state.tool_calls.get_mut(item_id) {
                    if let Some(args) = ev["delta"].as_str() {
                        if !args.is_empty() {
                            entry.2.push_str(args);
                            on_delta(ProviderStreamEvent::ToolCall(
                                ToolCallStreamEvent::ArgsDelta {
                                    stream_id: item_id,
                                    call_id: (!entry.0.is_empty()).then_some(entry.0.as_str()),
                                    tool_name: (!entry.1.is_empty()).then_some(entry.1.as_str()),
                                    delta: args,
                                },
                            ));
                        }
                    }
                }
            }
        }
        "response.function_call_arguments.done" => {
            if let Some(item_id) = ev["item_id"].as_str() {
                if let Some(entry) = state.tool_calls.get_mut(item_id) {
                    entry.2 = ev["arguments"].as_str().unwrap_or_default().to_string();
                    if !entry.0.is_empty() && !entry.1.is_empty() {
                        on_delta(ProviderStreamEvent::ToolCall(
                            ToolCallStreamEvent::Finished {
                                stream_id: item_id,
                                call_id: &entry.0,
                                tool_name: &entry.1,
                                arguments: &entry.2,
                            },
                        ));
                    }
                }
            }
        }
        "response.reasoning_summary_part.added" => {
            let item_id = reasoning_item_id(state, ev);
            let part_index = ev["summary_index"].as_u64().unwrap_or(0) as u32;
            on_delta(ProviderStreamEvent::Reasoning(
                ReasoningStreamEvent::PartStarted {
                    item_id,
                    part_index,
                    kind: ReasoningKind::Summary,
                },
            ));
        }
        "response.reasoning_summary_text.delta" => {
            if let Some(text) = ev["delta"].as_str().filter(|text| !text.is_empty()) {
                state.reasoning.push_str(text);
                on_delta(ProviderStreamEvent::Reasoning(
                    ReasoningStreamEvent::Delta {
                        item_id: reasoning_item_id(state, ev),
                        part_index: ev["summary_index"].as_u64().unwrap_or(0) as u32,
                        kind: ReasoningKind::Summary,
                        delta: text,
                    },
                ));
            }
        }
        "response.reasoning_summary_text.done" => {
            on_delta(ProviderStreamEvent::Reasoning(
                ReasoningStreamEvent::PartFinished {
                    item_id: reasoning_item_id(state, ev),
                    part_index: ev["summary_index"].as_u64().unwrap_or(0) as u32,
                    kind: ReasoningKind::Summary,
                    content: ev["text"].as_str(),
                },
            ));
        }
        "response.reasoning.delta" => {
            if let Some(text) = ev["delta"].as_str().filter(|text| !text.is_empty()) {
                state.reasoning.push_str(text);
                on_delta(ProviderStreamEvent::Reasoning(
                    ReasoningStreamEvent::Delta {
                        item_id: reasoning_item_id(state, ev),
                        part_index: ev["content_index"].as_u64().unwrap_or(0) as u32,
                        kind: ReasoningKind::Raw,
                        delta: text,
                    },
                ));
            }
        }
        "response.reasoning.done" => {
            on_delta(ProviderStreamEvent::Reasoning(
                ReasoningStreamEvent::PartFinished {
                    item_id: reasoning_item_id(state, ev),
                    part_index: ev["content_index"].as_u64().unwrap_or(0) as u32,
                    kind: ReasoningKind::Raw,
                    content: ev["text"].as_str(),
                },
            ));
        }
        "response.completed" | "response.done" => {
            state.saw_completed = true;
            if let Some(u) = ev.get("response").and_then(|r| r.get("usage")) {
                state.usage = parse_usage(u);
            }
        }
        "response.failed" => state.error = Some(classify_openai_stream_error(ev, now_secs)),
        "response.incomplete" => {
            let reason = ev
                .get("response")
                .and_then(|r| r.get("incomplete_details"))
                .and_then(|d| d.get("reason"))
                .and_then(|r| r.as_str())
                .unwrap_or("unknown");
            match incomplete_ending(reason) {
                Ok(ending) => {
                    state.ending = ending;
                    state.finish_reason = Some(reason.to_owned());
                    if let Some(usage) = ev.get("response").and_then(|r| r.get("usage")) {
                        state.usage = parse_usage(usage);
                    }
                }
                Err(error) => state.error = Some(error),
            }
        }
        _ => {}
    }
}

/// An incomplete response at the output limit ends the reply there; any
/// other reason fails it.
fn incomplete_ending(reason: &str) -> Result<Ending, ProviderError> {
    if reason == "max_output_tokens" {
        return Ok(Ending::OutputLimit);
    }
    let message = format!("incomplete response returned, reason: {reason}");
    Err(if reason == "content_filter" {
        ProviderError::InvalidResponse(message)
    } else {
        ProviderError::Stream(message)
    })
}

pub async fn read_stream(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    on_delta: &(dyn Fn(ProviderStreamEvent) + Send + Sync),
    now_secs: u64,
) -> Result<ParsedResponse, ProviderError> {
    let mut state = StreamState::default();

    sse::read_events(resp, cancel, |event| {
        let ev = crate::error::parse_openai_stream_event(event)?;
        apply_sse_event(&mut state, &ev, &mut |d| on_delta(d), now_secs);
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        Ok(())
    })
    .await?;

    state.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FunctionSchema;
    use protocol::{Content, ContentPart, FunctionCall, Message, Role, ToolCall};
    use serde_json::json;

    fn message(role: Role, content: Option<Content>) -> Message {
        Message {
            role,
            content,
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    fn user(text: &str) -> Message {
        message(Role::User, Some(Content::Text(text.into())))
    }

    fn system(text: &str) -> Message {
        message(Role::System, Some(Content::Text(text.into())))
    }

    fn assistant_text(text: &str) -> Message {
        message(Role::Assistant, Some(Content::Text(text.into())))
    }

    fn assistant_calls(calls: Vec<ToolCall>) -> Message {
        Message {
            role: Role::Assistant,
            content: None,
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: Some(calls),
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    fn tool_msg(call_id: Option<&str>, output: &str) -> Message {
        Message {
            role: Role::Tool,
            content: Some(Content::Text(output.into())),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: None,
            tool_call_id: call_id.map(String::from),
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        }
    }

    fn cfg() -> ModelConfig {
        ModelConfig::default()
    }

    fn completed_state() -> StreamState {
        StreamState {
            saw_completed: true,
            ..Default::default()
        }
    }

    // ---- parse_usage ----

    #[test]
    fn parse_usage_subtracts_cached_from_input_tokens() {
        let v = json!({
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 30},
            "output_tokens": 40,
            "output_tokens_details": {"reasoning_tokens": 5},
            "total_tokens": 140,
        });
        let u = parse_usage(&v);
        assert_eq!(u.context_tokens, Some(140));
        assert_eq!(u.prompt_tokens, Some(70));
        assert_eq!(u.completion_tokens, Some(40));
        assert_eq!(u.cache_read_tokens, Some(30));
        assert_eq!(u.reasoning_tokens, Some(5));
        assert_eq!(u.cache_write_tokens, None);
    }

    #[test]
    fn parse_usage_handles_cached_exceeding_input_via_saturating_sub() {
        let v = json!({
            "input_tokens": 10,
            "input_tokens_details": {"cached_tokens": 50},
        });
        assert_eq!(parse_usage(&v).prompt_tokens, Some(0));
    }

    #[test]
    fn parse_usage_passes_through_input_when_no_cached_field() {
        let v = json!({"input_tokens": 42, "output_tokens": 3});
        assert_eq!(parse_usage(&v).prompt_tokens, Some(42));
        assert_eq!(parse_usage(&v).context_tokens, Some(45));
    }

    #[test]
    fn parse_usage_empty_object_yields_all_none() {
        let v = json!({});
        let u = parse_usage(&v);
        assert_eq!(u.prompt_tokens, None);
        assert_eq!(u.completion_tokens, None);
        assert_eq!(u.cache_read_tokens, None);
        assert_eq!(u.reasoning_tokens, None);
    }

    // ---- build_body ----

    #[test]
    fn build_body_collects_system_messages_into_instructions_joined_by_newline() {
        let msgs = vec![system("a"), system("b"), user("hi")];
        let body = build_body(&msgs, &[], "gpt-x", ReasoningEffort::Off, &cfg());
        assert_eq!(body["instructions"], "a\nb");
        assert_eq!(body["input"][0]["role"], "user");
    }

    #[test]
    fn build_body_user_text_serialized_as_string() {
        let body = build_body(&[user("hello")], &[], "m", ReasoningEffort::Off, &cfg());
        assert_eq!(body["input"][0]["content"], "hello");
    }

    #[test]
    fn build_body_user_parts_serialized_as_input_text_and_input_image() {
        let m = Message {
            role: Role::User,
            content: Some(Content::Parts(vec![
                ContentPart::Text {
                    text: "see this".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://x/y.png".into(),
                    label: None,
                },
            ])),
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());
        let parts = &body["input"][0]["content"];
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[0]["text"], "see this");
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[1]["image_url"], "https://x/y.png");
    }

    #[test]
    fn build_body_user_none_content_serialized_as_empty_string() {
        let m = Message {
            role: Role::User,
            content: None,
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());
        assert_eq!(body["input"][0]["content"], "");
    }

    #[test]
    fn build_codex_body_user_text_serialized_as_tagged_input_text_message() {
        let body = build_codex_body(&[user("hello")], &[], "m", ReasoningEffort::Off, &cfg());
        let msg = &body["input"][0];
        assert_eq!(msg["type"], "message");
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"][0]["type"], "input_text");
        assert_eq!(msg["content"][0]["text"], "hello");
    }

    #[test]
    fn build_codex_body_user_parts_serialized_inside_tagged_message() {
        let m = Message {
            role: Role::User,
            content: Some(Content::Parts(vec![
                ContentPart::Text {
                    text: "look".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://x/y.png".into(),
                    label: None,
                },
            ])),
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_codex_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());
        let msg = &body["input"][0];
        assert_eq!(msg["type"], "message");
        assert_eq!(msg["content"][0]["type"], "input_text");
        assert_eq!(msg["content"][0]["text"], "look");
        assert_eq!(msg["content"][1]["type"], "input_image");
        assert_eq!(msg["content"][1]["image_url"], "https://x/y.png");
    }

    #[test]
    fn build_codex_body_user_none_content_serialized_as_empty_input_text() {
        let m = Message {
            role: Role::User,
            content: None,
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_codex_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());
        let msg = &body["input"][0];
        assert_eq!(msg["type"], "message");
        assert_eq!(msg["content"][0]["type"], "input_text");
        assert_eq!(msg["content"][0]["text"], "");
    }

    #[test]
    fn build_codex_body_sets_store_and_omits_unsupported_sampling_fields() {
        let mut c = cfg();
        c.temperature = Some(0.7);
        c.top_p = Some(0.9);
        c.max_tokens = Some(123);
        let body = build_codex_body(&[user("hello")], &[], "m", ReasoningEffort::Off, &c);
        assert_eq!(body["store"], false);
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("max_output_tokens").is_none());
    }

    #[test]
    fn build_body_assistant_with_content_emits_output_text_message() {
        let body = build_body(
            &[assistant_text("hi back")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
        );
        let msg = &body["input"][0];
        assert_eq!(msg["type"], "message");
        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["content"][0]["type"], "output_text");
        assert_eq!(msg["content"][0]["text"], "hi back");
    }

    #[test]
    fn build_body_assistant_without_content_skips_message_entry() {
        let m = Message {
            role: Role::Assistant,
            content: None,
            reasoning_content: None,

            reasoning_details: None,
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());
        assert!(body["input"].as_array().unwrap().is_empty());
    }

    #[test]
    fn build_body_strips_replayed_reasoning_item_ids() {
        let m = Message {
            role: Role::Assistant,
            content: None,
            reasoning_content: None,
            reasoning_details: Some(vec![ReasoningBlock {
                provider: ReasoningBlock::OPENAI_RESPONSES.to_string(),
                data: json!({
                    "type": "reasoning",
                    "id": "rs_0638b310c39c8750016a1de93c61b4819191b4c8d21301d82f",
                    "summary": [{"type": "summary_text", "text": "thought"}],
                }),
            }]),
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };

        let body = build_body(&[m], &[], "m", ReasoningEffort::Off, &cfg());

        assert_eq!(body["input"][0]["type"], "reasoning");
        assert!(body["input"][0].get("id").is_none());
        assert_eq!(body["input"][0]["summary"][0]["text"], "thought");
    }

    #[test]
    fn build_body_assistant_emits_function_call_entries_for_tool_calls() {
        let calls = vec![ToolCall::new(
            "call-1".into(),
            FunctionCall {
                name: "search".into(),
                arguments: r#"{"q":"rust"}"#.into(),
            },
        )];
        let body = build_body(
            &[assistant_calls(calls)],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
        );
        let fc = &body["input"][0];
        assert_eq!(fc["type"], "function_call");
        assert_eq!(fc["call_id"], "call-1");
        assert_eq!(fc["name"], "search");
        assert_eq!(fc["arguments"], r#"{"q":"rust"}"#);
    }

    #[test]
    fn build_body_assistant_tool_call_arguments_default_to_empty_object_when_invalid_json() {
        let calls = vec![ToolCall::new(
            "id".into(),
            FunctionCall {
                name: "n".into(),
                arguments: "not-json".into(),
            },
        )];
        let body = build_body(
            &[assistant_calls(calls)],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
        );
        assert_eq!(body["input"][0]["arguments"], "{}");
    }

    #[test]
    fn build_body_tool_message_emits_function_call_output_with_call_id() {
        let body = build_body(
            &[tool_msg(Some("call-x"), "result")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
        );
        let out = &body["input"][0];
        assert_eq!(out["type"], "function_call_output");
        assert_eq!(out["call_id"], "call-x");
        assert_eq!(out["output"], "result");
    }

    #[test]
    fn build_codex_body_serializes_captured_tool_result_image() {
        let data_url = "data:image/png;base64,iVBORw0KGgppbWFnZS1ieXRlcw==";
        let tool = Message::tool("call-image".into(), "image file attached", false)
            .with_attachments(vec![protocol::ToolAttachment::from_base64(
                ToolAttachmentModality::Image,
                "image/png",
                "iVBORw0KGgppbWFnZS1ieXRlcw==",
                None,
            )]);
        let config = ModelConfig {
            input_modalities: Some(vec!["text".into(), "image".into()]),
            ..cfg()
        };

        let body = build_codex_body(&[tool], &[], "m", ReasoningEffort::Off, &config);
        let output = body["input"][0]["output"].as_array().unwrap();
        assert_eq!(
            output[0],
            json!({"type": "input_text", "text": "image file attached"})
        );
        assert_eq!(
            output[1],
            json!({
                "type": "input_image",
                "image_url": data_url,
                "detail": "high",
            })
        );
    }

    #[test]
    fn build_body_tool_message_without_call_id_uses_missing_call_id_marker() {
        for call_id in [None, Some("")] {
            let body = build_body(
                &[tool_msg(call_id, "result")],
                &[],
                "m",
                ReasoningEffort::Off,
                &cfg(),
            );
            assert_eq!(body["input"][0]["call_id"], "missing_call_id");
        }
    }

    #[test]
    fn build_body_serializes_tools_when_provided() {
        let tools = vec![ToolDefinition::new(FunctionSchema {
            name: "do".into(),
            description: "desc".into(),
            parameters: json!({"type":"object"}),
        })];
        let body = build_body(&[user("hi")], &tools, "m", ReasoningEffort::Off, &cfg());
        let t = &body["tools"][0];
        assert_eq!(t["type"], "function");
        assert_eq!(t["name"], "do");
        assert_eq!(t["description"], "desc");
        assert_eq!(t["parameters"]["type"], "object");
    }

    #[test]
    fn build_body_omits_tools_field_when_none() {
        let body = build_body(&[user("hi")], &[], "m", ReasoningEffort::Off, &cfg());
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn build_body_sets_temperature_and_top_p_only_when_provided() {
        let mut c = cfg();
        c.temperature = Some(0.7);
        c.top_p = Some(0.9);
        let body = build_body(&[user("hi")], &[], "m", ReasoningEffort::Off, &c);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["top_p"], 0.9);

        let body = build_body(&[user("hi")], &[], "m", ReasoningEffort::Off, &cfg());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn build_body_emits_reasoning_block_only_when_effort_is_on() {
        let body = build_body(&[user("hi")], &[], "m", ReasoningEffort::High, &cfg());
        assert_eq!(body["reasoning"]["effort"], ReasoningEffort::High.label());
        assert_eq!(body["reasoning"]["summary"], "auto");

        let body = build_body(&[user("hi")], &[], "m", ReasoningEffort::Off, &cfg());
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn build_body_preserves_extended_reasoning_effort_labels() {
        for effort in [
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
            ReasoningEffort::Ultra,
            ReasoningEffort::Custom("persistent".into()),
        ] {
            let body = build_body(&[user("hi")], &[], "m", effort.clone(), &cfg());
            assert_eq!(body["reasoning"]["effort"], effort.label());
        }
    }

    #[test]
    fn build_body_includes_model_name() {
        let body = build_body(&[user("hi")], &[], "gpt-foo", ReasoningEffort::Off, &cfg());
        assert_eq!(body["model"], "gpt-foo");
    }

    // ---- parse_response ----

    #[test]
    fn parse_response_returns_error_when_output_missing() {
        let v = json!({});
        match parse_response(&v) {
            Err(ProviderError::InvalidResponse(_)) => {}
            other => panic!("expected InvalidResponse, got {:?}", other.is_ok()),
        }
    }

    #[test]
    fn parse_response_concatenates_output_text_parts_from_message_items() {
        let v = json!({
            "output": [
                {"type": "message", "content": [
                    {"type": "output_text", "text": "hello "},
                    {"type": "output_text", "text": "world"},
                ]}
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.content.as_deref(), Some("hello world"));
        assert!(r.reasoning.is_none());
        assert!(r.tool_calls.is_empty());
    }

    #[test]
    fn parse_response_extracts_function_calls() {
        let v = json!({
            "output": [
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{\"a\":1}"}
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].id, "c1");
        assert_eq!(r.tool_calls[0].function.name, "f");
        assert_eq!(r.tool_calls[0].function.arguments, "{\"a\":1}");
    }

    #[test]
    fn parse_response_preserves_missing_arguments_for_validation() {
        let v = json!({
            "output": [
                {"type": "function_call", "call_id": "c1", "name": "f"}
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert!(r.tool_calls[0].function.arguments.is_empty());
        assert!(matches!(
            r.validate(),
            Err(ProviderError::MalformedResponse { .. })
        ));
    }

    #[test]
    fn parse_response_reasoning_prefers_summary_over_content() {
        let v = json!({
            "output": [
                {"type": "reasoning",
                 "summary": [{"text": "sum1"}, {"text": "sum2"}],
                 "content": [{"text": "should-not-appear"}]}
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.reasoning.as_deref(), Some("sum1\nsum2"));
        assert_eq!(
            r.reasoning_parts,
            vec![
                CompletedReasoningPart {
                    kind: ReasoningKind::Summary,
                    content: "sum1".into(),
                },
                CompletedReasoningPart {
                    kind: ReasoningKind::Summary,
                    content: "sum2".into(),
                },
            ]
        );
    }

    #[test]
    fn parse_response_reasoning_falls_back_to_content_when_summary_empty() {
        let v = json!({
            "output": [
                {"type": "reasoning",
                 "summary": [],
                 "content": [{"text": "fallback"}]}
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.reasoning.as_deref(), Some("fallback"));
        assert_eq!(
            r.reasoning_parts,
            vec![CompletedReasoningPart {
                kind: ReasoningKind::Raw,
                content: "fallback".into(),
            }]
        );
    }

    #[test]
    fn parse_response_reasoning_none_when_both_summary_and_content_empty() {
        let v = json!({
            "output": [{"type": "reasoning"}],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert!(r.reasoning.is_none());
    }

    #[test]
    fn parse_response_ignores_unknown_output_types() {
        let v = json!({
            "output": [{"type": "wat"}],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        assert!(r.content.is_none());
        assert!(r.tool_calls.is_empty());
    }

    #[test]
    fn parse_response_propagates_usage() {
        let v = json!({
            "output": [],
            "usage": {"input_tokens": 5, "output_tokens": 3}
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.usage.prompt_tokens, Some(5));
        assert_eq!(r.usage.completion_tokens, Some(3));
    }

    // ---- apply_sse_event ----

    fn step(state: &mut StreamState, ev: serde_json::Value) {
        apply_sse_event(state, &ev, &mut |_| {}, 1_000);
    }

    #[test]
    fn sse_output_text_delta_appends_to_content_and_emits_text_delta() {
        let mut state = StreamState::default();
        let mut deltas: Vec<String> = Vec::new();
        apply_sse_event(
            &mut state,
            &json!({"type": "response.output_text.delta", "delta": "hi"}),
            &mut |d| {
                if let ProviderStreamEvent::TextDelta(t) = d {
                    deltas.push(t.into())
                }
            },
            1_000,
        );
        assert_eq!(state.content, "hi");
        assert_eq!(deltas, vec!["hi".to_string()]);
    }

    #[test]
    fn sse_output_text_delta_ignores_empty_string() {
        let mut state = StreamState::default();
        let mut called = false;
        apply_sse_event(
            &mut state,
            &json!({"type": "response.output_text.delta", "delta": ""}),
            &mut |_| called = true,
            1_000,
        );
        assert!(state.content.is_empty());
        assert!(!called);
    }

    #[test]
    fn sse_tool_call_streams_lifecycle_events_and_orders_final_calls() {
        let mut state = completed_state();
        let mut got = Vec::new();
        let mut on_delta = |event: ProviderStreamEvent<'_>| {
            if let ProviderStreamEvent::ToolCall(event) = event {
                got.push(match event {
                    ToolCallStreamEvent::Started {
                        stream_id,
                        call_id,
                        tool_name,
                    } => format!("start:{stream_id}:{call_id:?}:{tool_name:?}"),
                    ToolCallStreamEvent::ArgsDelta {
                        stream_id,
                        call_id,
                        tool_name,
                        delta,
                    } => format!("delta:{stream_id}:{call_id:?}:{tool_name:?}:{delta}"),
                    ToolCallStreamEvent::Finished {
                        stream_id,
                        call_id,
                        tool_name,
                        arguments,
                    } => format!("finish:{stream_id}:{call_id}:{tool_name}:{arguments}"),
                });
            }
        };

        apply_sse_event(
            &mut state,
            &json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i2", "call_id": "c2", "name": "second"},
            }),
            &mut on_delta,
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "first"},
            }),
            &mut on_delta,
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({"type": "response.function_call_arguments.delta", "item_id": "i2", "delta": "{\"n\":"}),
            &mut on_delta,
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({"type": "response.function_call_arguments.done", "item_id": "i2", "arguments": "{\"n\":2}"}),
            &mut on_delta,
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({"type": "response.function_call_arguments.done", "item_id": "i1", "arguments": "{\"n\":1}"}),
            &mut on_delta,
            1_000,
        );

        assert_eq!(
            got,
            vec![
                "start:i2:Some(\"c2\"):Some(\"second\")",
                "start:i1:Some(\"c1\"):Some(\"first\")",
                r#"delta:i2:Some("c2"):Some("second"):{"n":"#,
                "finish:i2:c2:second:{\"n\":2}",
                "finish:i1:c1:first:{\"n\":1}",
            ]
        );
        let response = state.finalize().unwrap();
        assert_eq!(
            response
                .tool_calls
                .iter()
                .map(|tool| tool.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c2", "c1"]
        );
    }

    #[test]
    fn sse_function_call_metadata_can_arrive_after_started() {
        let mut state = completed_state();
        let mut got = Vec::new();
        let mut on_delta = |event: ProviderStreamEvent<'_>| match event {
            ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Started {
                stream_id,
                call_id,
                tool_name,
            }) => got.push(format!("start:{stream_id}:{call_id:?}:{tool_name:?}")),
            ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Finished {
                stream_id,
                call_id,
                tool_name,
                arguments,
            }) => got.push(format!(
                "finish:{stream_id}:{call_id}:{tool_name}:{arguments}"
            )),
            _ => {}
        };

        apply_sse_event(
            &mut state,
            &json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1"},
            }),
            &mut on_delta,
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "id": "i1",
                    "call_id": "c1",
                    "name": "bash",
                    "arguments": "{}"
                },
            }),
            &mut on_delta,
            1_000,
        );

        assert_eq!(got, vec!["start:i1:None:None", "finish:i1:c1:bash:{}",]);
        let response = state.finalize().unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "c1");
    }

    #[test]
    fn sse_terminal_tool_fields_override_drafts_and_update_presentation() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "draft-id", "name": "draft-name"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.delta", "item_id": "i1", "delta": "{\"partial\":"
            }),
        );
        let mut finished = Vec::new();
        apply_sse_event(
            &mut state,
            &json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "id": "i1", "call_id": "final-id", "name": "final-name", "arguments": "{\"complete\":true}"}
            }),
            &mut |event| {
                if let ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Finished {
                    call_id,
                    tool_name,
                    arguments,
                    ..
                }) = event
                {
                    finished.push((
                        call_id.to_string(),
                        tool_name.to_string(),
                        arguments.to_string(),
                    ));
                }
            },
            1_000,
        );
        let parsed = state.finalize().unwrap();
        parsed.validate().unwrap();
        let call = &parsed.tool_calls[0];
        assert_eq!(call.id, "final-id");
        assert_eq!(call.function.name, "final-name");
        assert_eq!(call.function.arguments, "{\"complete\":true}");
        assert_eq!(
            finished,
            vec![(
                call.id.clone(),
                call.function.name.clone(),
                call.function.arguments.clone()
            )]
        );
    }

    #[test]
    fn sse_invalid_terminal_tool_fields_cannot_hide_behind_valid_drafts() {
        for (field, invalid) in [
            ("arguments", json!("[1,2]")),
            ("arguments", json!("{\"private-argument\":")),
            ("arguments", json!("")),
            ("arguments", json!({})),
            ("arguments", serde_json::Value::Null),
            ("call_id", json!("")),
            ("call_id", json!(17)),
            ("call_id", serde_json::Value::Null),
            ("name", json!("")),
            ("name", json!(17)),
            ("name", serde_json::Value::Null),
        ] {
            let mut state = completed_state();
            step(
                &mut state,
                json!({
                    "type": "response.output_item.added",
                    "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "test"}
                }),
            );
            step(
                &mut state,
                json!({
                    "type": "response.function_call_arguments.done", "item_id": "i1", "arguments": "{}"
                }),
            );
            let mut item = json!({"type": "function_call", "id": "i1"});
            item[field] = invalid;
            step(
                &mut state,
                json!({"type": "response.output_item.done", "item": item}),
            );
            step(
                &mut state,
                json!({"type": "response.completed", "response": {
                    "usage": {"input_tokens": 7, "output_tokens": 4}
                }}),
            );
            let parsed = state.finalize().unwrap();
            let error = parsed
                .validate()
                .expect_err("invalid terminal field must reject draft");
            assert!(!format!("{error:?}").contains("private-argument"));
            assert!(
                matches!(error, ProviderError::MalformedResponse { usage, .. }
                if usage.prompt_tokens == Some(7) && usage.completion_tokens == Some(4))
            );
        }
    }

    #[test]
    fn sse_omitted_terminal_tool_fields_retain_streamed_values() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "test"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.done", "item_id": "i1", "arguments": "{}"
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.output_item.done", "item": {"type": "function_call", "id": "i1"}
            }),
        );
        let parsed = state.finalize().unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.tool_calls[0].id, "c1");
        assert_eq!(parsed.tool_calls[0].function.name, "test");
        assert_eq!(parsed.tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn sse_function_call_added_then_args_delta_and_done() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "f"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "i1", "delta": "{\"a\":"
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "i1", "delta": "1}"
            }),
        );
        let r = state.finalize().unwrap();
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].id, "c1");
        assert_eq!(r.tool_calls[0].function.name, "f");
        assert_eq!(r.tool_calls[0].function.arguments, "{\"a\":1}");
    }

    #[test]
    fn sse_function_call_args_done_replaces_accumulated_args() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "f"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "i1", "delta": "garbage"
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1", "arguments": "{\"final\":true}"
            }),
        );
        let r = state.finalize().unwrap();
        assert_eq!(r.tool_calls[0].function.arguments, "{\"final\":true}");
    }

    #[test]
    fn sse_function_call_added_rejects_missing_metadata() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "", "call_id": "c1", "name": "f"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": ""}
            }),
        );
        assert!(matches!(
            state.finalize(),
            Err(ProviderError::MalformedResponse { .. })
        ));
    }

    #[test]
    fn sse_function_call_added_ignored_when_item_type_is_not_function_call() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "message", "id": "i1"}
            }),
        );
        assert!(state.tool_calls.is_empty());
    }

    #[test]
    fn sse_args_delta_ignored_when_item_id_unknown() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "unknown", "delta": "x"
            }),
        );
        assert!(state.tool_calls.is_empty());
    }

    #[test]
    fn sse_args_done_preserves_missing_arguments_for_validation() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "i1", "call_id": "c1", "name": "f"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1"
            }),
        );
        let r = state.finalize().unwrap();
        assert!(r.tool_calls[0].function.arguments.is_empty());
        assert!(matches!(
            r.validate(),
            Err(ProviderError::MalformedResponse { .. })
        ));
    }

    #[test]
    fn sse_reasoning_delta_appends_and_emits_thinking() {
        let mut state = StreamState::default();
        let mut thinking: Vec<String> = Vec::new();
        apply_sse_event(
            &mut state,
            &json!({"type": "response.reasoning.delta", "delta": "ponder"}),
            &mut |d| {
                if let ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta {
                    delta, ..
                }) = d
                {
                    thinking.push(delta.into())
                }
            },
            1_000,
        );
        apply_sse_event(
            &mut state,
            &json!({"type": "response.reasoning_summary_text.delta", "delta": "ing"}),
            &mut |d| {
                if let ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta {
                    delta, ..
                }) = d
                {
                    thinking.push(delta.into())
                }
            },
            1_000,
        );
        assert_eq!(state.reasoning, "pondering");
        assert_eq!(thinking, vec!["ponder", "ing"]);
    }

    #[test]
    fn sse_preserves_reasoning_summary_part_boundaries() {
        type CapturedEvent = (&'static str, String, u32, ReasoningKind, String);

        fn capture(event: ProviderStreamEvent<'_>, events: &mut Vec<CapturedEvent>) {
            match event {
                ProviderStreamEvent::Reasoning(ReasoningStreamEvent::PartStarted {
                    item_id,
                    part_index,
                    kind,
                }) => events.push((
                    "started",
                    item_id.to_string(),
                    part_index,
                    kind,
                    String::new(),
                )),
                ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta {
                    item_id,
                    part_index,
                    kind,
                    delta,
                }) => events.push((
                    "delta",
                    item_id.to_string(),
                    part_index,
                    kind,
                    delta.to_string(),
                )),
                ProviderStreamEvent::Reasoning(ReasoningStreamEvent::PartFinished {
                    item_id,
                    part_index,
                    kind,
                    content,
                }) => events.push((
                    "finished",
                    item_id.to_string(),
                    part_index,
                    kind,
                    content.unwrap_or_default().to_string(),
                )),
                _ => {}
            }
        }

        let mut state = StreamState::default();
        let mut events = Vec::new();

        for event in [
            json!({
                "type": "response.output_item.added",
                "item": {"type": "reasoning", "id": "rs_1"},
            }),
            json!({
                "type": "response.reasoning_summary_part.added",
                "summary_index": 3,
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "summary_index": 3,
                "delta": "**Checking accounting**\n\n<!-- -->",
            }),
            json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": "rs_1",
                "summary_index": 3,
                "text": "**Checking accounting**\n\n<!-- -->",
            }),
        ] {
            apply_sse_event(
                &mut state,
                &event,
                &mut |event| capture(event, &mut events),
                1_000,
            );
        }

        assert_eq!(
            events,
            vec![
                (
                    "started",
                    "rs_1".into(),
                    3,
                    ReasoningKind::Summary,
                    String::new()
                ),
                (
                    "delta",
                    "rs_1".into(),
                    3,
                    ReasoningKind::Summary,
                    "**Checking accounting**\n\n<!-- -->".into(),
                ),
                (
                    "finished",
                    "rs_1".into(),
                    3,
                    ReasoningKind::Summary,
                    "**Checking accounting**\n\n<!-- -->".into(),
                ),
            ]
        );
    }

    #[test]
    fn sse_reasoning_item_done_precedes_answer_text() {
        let mut state = StreamState::default();
        let mut events = Vec::new();

        for event in [
            json!({
                "type": "response.output_item.added",
                "item": {"type": "reasoning", "id": "rs_1"},
            }),
            json!({
                "type": "response.reasoning_summary_part.added",
                "summary_index": 0,
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "summary_index": 0,
                "delta": "**Checking accounting**",
            }),
            json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{
                        "type": "summary_text",
                        "text": "**Checking accounting**",
                    }],
                    "encrypted_content": "enc",
                },
            }),
            json!({
                "type": "response.output_text.delta",
                "delta": "Final answer",
            }),
        ] {
            apply_sse_event(
                &mut state,
                &event,
                &mut |event| match event {
                    ProviderStreamEvent::Reasoning(ReasoningStreamEvent::PartStarted {
                        ..
                    }) => events.push("reasoning_started".to_string()),
                    ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta { .. }) => {
                        events.push("reasoning_delta".to_string())
                    }
                    ProviderStreamEvent::Reasoning(ReasoningStreamEvent::PartFinished {
                        content,
                        ..
                    }) => events.push(format!(
                        "reasoning_finished:{}",
                        content.unwrap_or_default()
                    )),
                    ProviderStreamEvent::Reasoning(ReasoningStreamEvent::ItemFinished {
                        item_id,
                    }) => events.push(format!("reasoning_item_finished:{item_id}")),
                    ProviderStreamEvent::TextDelta(text) => {
                        events.push(format!("text:{text}"));
                    }
                    ProviderStreamEvent::ToolCall(_) | ProviderStreamEvent::DraftRejected => {}
                },
                1_000,
            );
        }

        assert_eq!(
            events,
            [
                "reasoning_started",
                "reasoning_delta",
                "reasoning_item_finished:rs_1",
                "text:Final answer",
            ]
        );
    }

    #[test]
    fn sse_completed_event_extracts_usage() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.completed",
                "response": {"usage": {"input_tokens": 8, "output_tokens": 2}}
            }),
        );
        assert_eq!(state.usage.prompt_tokens, Some(8));
        assert_eq!(state.usage.completion_tokens, Some(2));
    }

    #[test]
    fn sse_done_event_also_extracts_usage() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.done",
                "response": {"usage": {"input_tokens": 1}}
            }),
        );
        assert_eq!(state.usage.prompt_tokens, Some(1));
    }

    #[test]
    fn sse_failed_rate_limit_sets_rate_limited_error() {
        let mut state = StreamState::default();
        let resets_at = unix_now() + 30;
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"code": "rate_limit_exceeded", "resets_at": resets_at}}
            }),
        );
        match state.error.unwrap() {
            ProviderError::RateLimited { resets_at: actual } => assert_eq!(actual, Some(resets_at)),
            e => panic!("expected RateLimited, got {e:?}"),
        }
    }

    #[test]
    fn sse_failed_rate_limit_without_retry_time_stays_rate_limited() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"code": "rate_limit_exceeded", "message": "request rate exceeded"}}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::RateLimited { resets_at: None }
        ));
    }

    #[test]
    fn sse_failed_rate_limit_with_long_retry_window_stays_rate_limited() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"code": "rate_limit_exceeded", "message": "try again in 3600s"}}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::RateLimited { resets_at: Some(_) }
        ));
    }

    #[test]
    fn sse_failed_usage_limit_reached_sets_quota_exceeded() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"type": "usage_limit_reached"}}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::QuotaExceeded { .. }
        ));
    }

    #[test]
    fn sse_failed_quota_codes_set_quota_exceeded() {
        for code in ["insufficient_quota", "billing_not_active"] {
            let mut state = StreamState::default();
            step(
                &mut state,
                json!({
                    "type": "response.failed",
                    "response": {"error": {"code": code, "message": "nope"}}
                }),
            );
            assert!(matches!(
                state.error.unwrap(),
                ProviderError::QuotaExceeded { .. }
            ));
        }
    }

    #[test]
    fn sse_failed_context_length_sets_invalid_response() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"code": "context_length_exceeded", "message": "too long"}}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::InvalidResponse(_)
        ));
    }

    #[test]
    fn sse_failed_cyber_policy_code_preserves_message() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {
                    "code": "cyber_policy",
                    "message": "This request has been flagged for possible cybersecurity risk."
                }}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::CyberPolicy { message }
                if message == "This request has been flagged for possible cybersecurity risk."
        ));
    }

    #[test]
    fn sse_failed_cyber_policy_message_is_classified_without_code() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {
                    "code": "unknown",
                    "message": "This content was flagged for possible cybersecurity risk."
                }}
            }),
        );
        assert!(matches!(
            state.error.unwrap(),
            ProviderError::CyberPolicy { .. }
        ));
    }

    #[test]
    fn sse_failed_unknown_code_is_terminal_and_sanitized() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "response.failed",
                "response": {"error": {"code": "wat", "message": "oops"}}
            }),
        );
        match state.error.unwrap() {
            ProviderError::InvalidResponse(message) => assert_eq!(message, "upstream error event"),
            e => panic!("expected InvalidResponse, got {e:?}"),
        }
    }

    #[test]
    fn sse_incomplete_retries_only_transient_failures() {
        for reason in ["max_output_tokens", "content_filter", "interrupted"] {
            let mut state = StreamState::default();
            step(
                &mut state,
                json!({
                    "type": "response.incomplete",
                    "response": {"incomplete_details": {"reason": reason}}
                }),
            );
            if reason == "max_output_tokens" {
                assert_eq!(state.finalize().unwrap().ending, Ending::OutputLimit);
            } else {
                let error = state.error.unwrap();
                assert!(error.to_string().contains(reason));
                assert_eq!(
                    crate::retry_delay_for(&error, 0, None, 0).is_some(),
                    reason == "interrupted"
                );
            }
        }
    }

    #[test]
    fn sse_unknown_event_type_ignored() {
        let mut state = StreamState::default();
        step(&mut state, json!({"type": "something.unknown"}));
        // No state change, no panic.
        assert!(state.content.is_empty());
        assert!(state.error.is_none());
    }

    // ---- finalize ----

    #[test]
    fn finalize_returns_stream_error_without_completed() {
        let state = StreamState::default();
        assert!(matches!(state.finalize(), Err(ProviderError::Stream(_))));
    }

    #[test]
    fn finalize_returns_error_when_state_error_set() {
        let state = StreamState {
            error: Some(ProviderError::QuotaExceeded {
                body: "x".into(),
                resets_at: None,
            }),
            ..Default::default()
        };
        assert!(matches!(
            state.finalize(),
            Err(ProviderError::QuotaExceeded { .. })
        ));
    }

    #[test]
    fn finalize_preserves_entire_tool_batch_for_validation() {
        let mut state = StreamState {
            saw_completed: true,
            ..Default::default()
        };
        state
            .tool_calls
            .insert("i1".into(), ("".into(), "name".into(), "{}".into()));
        state
            .tool_calls
            .insert("i2".into(), ("c2".into(), "".into(), "{}".into()));
        state
            .tool_calls
            .insert("i3".into(), ("c3".into(), "n3".into(), "{}".into()));
        let r = state.finalize().unwrap();
        assert_eq!(r.tool_calls.len(), 3);
        assert_eq!(r.tool_calls[2].id, "c3");
        assert!(matches!(
            r.validate(),
            Err(ProviderError::MalformedResponse { .. })
        ));
    }

    #[test]
    fn missing_stream_item_id_rejects_batch_with_reported_usage() {
        for event in ["response.output_item.added", "response.output_item.done"] {
            let mut state = completed_state();
            step(
                &mut state,
                json!({
                    "type": event,
                    "item": {"type": "function_call", "call_id": "call", "name": "test", "arguments": "{\"private-argument\":1}"}
                }),
            );
            step(
                &mut state,
                json!({"type": "response.completed", "response": {"usage": {"input_tokens": 7, "output_tokens": 4}}}),
            );
            let error = state.finalize().err().expect("missing item id must fail");
            assert!(!format!("{error:?}").contains("private-argument"));
            assert!(
                matches!(error, ProviderError::MalformedResponse { usage, .. }
                if usage.prompt_tokens == Some(7) && usage.completion_tokens == Some(4))
            );
        }
    }

    #[test]
    fn finalize_empty_content_and_reasoning_become_none() {
        let state = StreamState {
            saw_completed: true,
            ..Default::default()
        };
        let r = state.finalize().unwrap();
        assert!(r.content.is_none());
        assert!(r.reasoning.is_none());
        assert!(r.tool_calls.is_empty());
        assert!(r.reasoning_blocks.is_none());
    }

    // ---- reasoning round-trip ----

    #[test]
    fn build_body_requests_encrypted_reasoning_when_effort_on() {
        let body = build_body(&[user("hi")], &[], "gpt-5", ReasoningEffort::High, &cfg());
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
    }

    #[test]
    fn build_body_omits_include_when_effort_off() {
        let body = build_body(&[user("hi")], &[], "gpt-5", ReasoningEffort::Off, &cfg());
        assert!(body.get("include").is_none());
    }

    #[test]
    fn parse_response_captures_reasoning_items_without_server_id() {
        let v = json!({
            "output": [
                {"type": "reasoning", "id": "rs_1", "summary": [{"text": "sum"}], "encrypted_content": "enc"},
                {"type": "message", "content": [{"type": "output_text", "text": "answer"}]},
            ],
            "usage": {}
        });
        let r = parse_response(&v).unwrap();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].provider, "openai_responses");
        assert!(blocks[0].data.get("id").is_none());
        assert_eq!(blocks[0].data["encrypted_content"], "enc");
    }

    #[test]
    fn sse_output_item_done_reasoning_captured_without_server_id() {
        let mut state = completed_state();
        step(
            &mut state,
            json!({
                "type": "response.output_item.done",
                "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc", "summary": []}
            }),
        );
        let r = state.finalize().unwrap();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert!(blocks[0].data.get("id").is_none());
        assert_eq!(blocks[0].data["encrypted_content"], "enc");
    }

    #[test]
    fn build_body_prepends_reasoning_items_before_message_and_function_call() {
        let calls = vec![ToolCall::new(
            "c1".into(),
            FunctionCall {
                name: "f".into(),
                arguments: "{}".into(),
            },
        )];
        let mut m = assistant_calls(calls);
        m.content = Some(protocol::Content::Text("answer".into()));
        m.reasoning_details = Some(vec![ReasoningBlock {
            provider: ReasoningBlock::OPENAI_RESPONSES.to_string(),
            data: json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"}),
        }]);
        let body = build_body(&[m], &[], "gpt-5", ReasoningEffort::Off, &cfg());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "reasoning");
        assert!(input[0].get("id").is_none());
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[2]["type"], "function_call");
    }

    #[test]
    fn build_body_skips_reasoning_blocks_from_other_providers() {
        let mut m = assistant_text("answer");
        m.reasoning_details = Some(vec![ReasoningBlock {
            provider: ReasoningBlock::ANTHROPIC.to_string(),
            data: json!({"type": "thinking", "thinking": "x"}),
        }]);
        let body = build_body(&[m], &[], "gpt-5", ReasoningEffort::Off, &cfg());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
    }
}
