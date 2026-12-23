use crate::image_fit::{ImageFitter, ImageLimits};
use crate::sse;
use crate::{
    non_empty, non_empty_blocks, parse_claude_model_version, sum_tokens,
    tool::{tool_result_media, ToolResultMedia},
    CacheConfig, ClaudeModelFamily, CompletedReasoningPart, Ending, ModelConfig, ParsedResponse,
    ProviderError, ProviderStreamEvent, ReasoningStreamEvent, ToolCallDraft, ToolDefinition,
};
use protocol::{
    FunctionCall, Message, ReasoningBlock, ReasoningEffort, ReasoningKind, Role, TokenUsage,
    ToolAttachment, ToolAttachmentModality, ToolCall,
};
use std::collections::{BTreeMap, HashMap};

fn cache_control_value(cache: &CacheConfig) -> serde_json::Value {
    if cache.ttl_long {
        serde_json::json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        serde_json::json!({"type": "ephemeral"})
    }
}

fn stamp_cache_control(v: &mut serde_json::Value, cache: &CacheConfig) {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("cache_control".into(), cache_control_value(cache));
    }
}

/// Anthropic rejects requests with more than 4 `cache_control` markers.
fn count_cache_breakpoints(body: &serde_json::Value) -> usize {
    fn walk(v: &serde_json::Value, count: &mut usize) {
        match v {
            serde_json::Value::Object(m) => {
                if m.contains_key("cache_control") {
                    *count += 1;
                }
                for (_, child) in m {
                    walk(child, count);
                }
            }
            serde_json::Value::Array(a) => {
                for child in a {
                    walk(child, count);
                }
            }
            _ => {}
        }
    }
    let mut count = 0;
    walk(body, &mut count);
    count
}

fn supports_adaptive_thinking(model: &str) -> bool {
    let Some(version) = parse_claude_model_version(model) else {
        return false;
    };
    matches!(
        version.family,
        Some(ClaudeModelFamily::Opus | ClaudeModelFamily::Sonnet)
    ) && version.at_least(4, 6)
}

/// Default per-level thinking budgets. Mirrors pi-mono.
fn default_thinking_budgets() -> protocol::ThinkingBudgets {
    protocol::ThinkingBudgets {
        low: 2048,
        medium: 8192,
        high: 16384,
        max: 16384,
    }
}

/// Bump `max_tokens` by the thinking budget so content still has room
/// after thinking. If the cap is smaller than the budget, shrink the
/// budget to leave at least `min_output` tokens for content.
fn adjust_max_tokens_for_thinking(base: u32, budget: u32) -> (u32, u32) {
    let min_output = 1024;
    let max_tokens = base.saturating_add(budget);
    if max_tokens <= budget {
        let adjusted = max_tokens.saturating_sub(min_output);
        (max_tokens, adjusted)
    } else {
        (max_tokens, budget)
    }
}

fn parse_cache_write_tokens(u: &serde_json::Value) -> Option<u32> {
    u["cache_creation_input_tokens"]
        .as_u64()
        .map(|n| n as u32)
        .or_else(|| {
            let cc = u.get("cache_creation")?;
            let a = cc["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0);
            let b = cc["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0);
            if a + b > 0 {
                Some((a + b) as u32)
            } else {
                None
            }
        })
}

fn context_tokens_from_usage(usage: &TokenUsage) -> Option<u32> {
    // Total input = input_tokens + cache_read_input_tokens + cache_creation_input_tokens.
    // Context window = total input + output_tokens.
    sum_tokens([
        usage.prompt_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.completion_tokens,
    ])
}

fn parse_usage(u: &serde_json::Value) -> TokenUsage {
    let mut usage = TokenUsage {
        prompt_tokens: u["input_tokens"].as_u64().map(|n| n as u32),
        completion_tokens: u["output_tokens"].as_u64().map(|n| n as u32),
        cache_read_tokens: u["cache_read_input_tokens"].as_u64().map(|n| n as u32),
        cache_write_tokens: parse_cache_write_tokens(u),
        reasoning_tokens: None,
        context_tokens: None,
    };
    usage.context_tokens = context_tokens_from_usage(&usage);
    usage
}

fn anthropic_image_source(url: &str) -> serde_json::Value {
    match protocol::image::split_data_url(url) {
        Some((media_type, data)) => anthropic_base64_image(media_type, data),
        None => serde_json::json!({"type": "url", "url": url}),
    }
}

/// The API scales images down to at most 2576 pixels a side, rejects sides
/// over 8000, or over 3000 once a request holds more than 20 images, and
/// rejects more than 10 MB of base64. One size for every request keeps the
/// prompt cache valid as images add up.
const IMAGE_LIMITS: ImageLimits = ImageLimits {
    side: 2576,
    base64_bytes: 10 * 1024 * 1024,
};

fn anthropic_base64_image(media_type: &str, data: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "base64",
        "media_type": media_type,
        "data": data,
    })
}

/// The base64 images in the user messages and tool results of `body`.
fn base64_images(body: &mut serde_json::Value) -> Vec<&mut serde_json::Value> {
    fn collect<'a>(
        content: &'a mut serde_json::Value,
        images: &mut Vec<&'a mut serde_json::Value>,
    ) {
        for block in content.as_array_mut().into_iter().flatten() {
            match block["type"].as_str() {
                Some("image") if block["source"]["type"] == "base64" => {
                    images.push(&mut block["source"]);
                }
                Some("tool_result") => collect(&mut block["content"], images),
                _ => {}
            }
        }
    }
    let mut images = Vec::new();
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        collect(&mut message["content"], &mut images);
    }
    images
}

/// `body` with every image within the API's limits. Decoding and scaling
/// take long enough to need a thread of their own.
pub(crate) async fn fit_images(
    mut body: serde_json::Value,
    fitter: &ImageFitter,
) -> serde_json::Value {
    if base64_images(&mut body).is_empty() {
        return body;
    }
    let fitter = fitter.clone();
    let fitting = tokio::task::spawn_blocking(move || {
        for source in base64_images(&mut body) {
            let fitted = source["data"]
                .as_str()
                .and_then(|data| fitter.fit(data, IMAGE_LIMITS));
            if let Some(fitted) = fitted {
                *source = anthropic_base64_image(fitted.mime, &fitted.base64);
            }
        }
        body
    });
    fitting.await.expect("fitting images does not panic")
}

/// The API rejects text blocks that hold only whitespace, so they are left out.
fn anthropic_text_block(text: &str) -> Option<serde_json::Value> {
    (!text.trim().is_empty()).then(|| serde_json::json!({"type": "text", "text": text}))
}

fn anthropic_content_blocks(content: Option<&protocol::Content>) -> Vec<serde_json::Value> {
    match content {
        Some(protocol::Content::Text(text)) => anthropic_text_block(text).into_iter().collect(),
        Some(protocol::Content::Parts(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                protocol::ContentPart::Text { text } => anthropic_text_block(text),
                protocol::ContentPart::ImageUrl { url, .. } => Some(serde_json::json!({
                    "type": "image",
                    "source": anthropic_image_source(url),
                })),
            })
            .collect(),
        None => Vec::new(),
    }
}

fn anthropic_file_attachment_block(attachment: ToolAttachment) -> serde_json::Value {
    match attachment.modality() {
        ToolAttachmentModality::Image => serde_json::json!({
            "type": "image",
            "source": anthropic_base64_image(attachment.mime(), attachment.base64_data()),
        }),
        ToolAttachmentModality::Pdf => serde_json::json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": attachment.mime(),
                "data": attachment.base64_data(),
            },
        }),
    }
}

/// Tool results take images and PDF documents.
const TOOL_RESULT_MODALITIES: &[ToolAttachmentModality] =
    &[ToolAttachmentModality::Image, ToolAttachmentModality::Pdf];

fn anthropic_tool_result_content(m: &Message, config: &ModelConfig) -> serde_json::Value {
    let ToolResultMedia { text, attachments } =
        tool_result_media(m, config, TOOL_RESULT_MODALITIES);
    if attachments.is_empty() {
        return serde_json::Value::String(text);
    }
    let blocks: Vec<serde_json::Value> = anthropic_text_block(&text)
        .into_iter()
        .chain(attachments.into_iter().map(anthropic_file_attachment_block))
        .collect();
    serde_json::Value::Array(blocks)
}

pub fn build_body(
    messages: &[Message],
    tools: &[ToolDefinition],
    model: &str,
    effort: ReasoningEffort,
    config: &ModelConfig,
    cache: &CacheConfig,
) -> serde_json::Value {
    let mut system_content: Option<String> = None;
    let mut content: Vec<serde_json::Value> = Vec::new();

    // Moving cache breakpoint: everything up through this user turn is
    // reused across in-turn assistant/tool round-trips.
    let mut last_user_idx: Option<usize> = None;

    for m in messages {
        match m.role {
            Role::System => {
                let text = m.content.as_ref().map(|c| c.as_text()).unwrap_or_default();
                match &mut system_content {
                    Some(s) => s.push_str(&format!("\n\n{}", text)),
                    None => system_content = Some(text.to_string()),
                }
            }
            Role::User => {
                let blocks = anthropic_content_blocks(m.content.as_ref());
                if blocks.is_empty() {
                    continue;
                }
                content.push(serde_json::json!({"role": "user", "content": blocks}));
                last_user_idx = Some(content.len() - 1);
            }
            Role::Assistant => {
                let mut message_content = Vec::new();
                // Thinking blocks (with signatures) must precede text and
                // tool_use blocks; the API rejects assistant turns that end
                // with a thinking block, but it requires the original
                // signed blocks be replayed when the turn ended with tool_use.
                if let Some(blocks) = &m.reasoning_details {
                    for block in blocks {
                        if block.provider == ReasoningBlock::ANTHROPIC {
                            message_content.push(block.data.clone());
                        }
                    }
                }
                if let Some(block) = m
                    .content
                    .as_ref()
                    .and_then(|c| anthropic_text_block(c.as_text()))
                {
                    message_content.push(block);
                }
                if let Some(tcs) = &m.tool_calls {
                    for tc in tcs {
                        message_content.push(serde_json::json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.function.name,
                            "input": serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                                .unwrap_or_else(|_| serde_json::json!({})),
                        }));
                    }
                }
                if message_content.is_empty() {
                    continue;
                }
                content.push(serde_json::json!({
                    "role": "assistant",
                    "content": message_content,
                }));
            }
            Role::Tool => {
                content.push(serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.as_deref().unwrap_or(""),
                        "content": anthropic_tool_result_content(m, config),
                    }],
                }));
            }
        }
    }

    let api_tools: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.function.name,
                "description": t.function.description,
                "input_schema": t.function.parameters,
            })
        })
        .collect();

    // Stamp before body construction takes ownership of `content`.
    if cache.anthropic_markers {
        if let Some(idx) = last_user_idx {
            if let Some(blocks) = content
                .get_mut(idx)
                .and_then(|m| m.get_mut("content"))
                .and_then(|c| c.as_array_mut())
            {
                if let Some(last_block) = blocks.last_mut() {
                    stamp_cache_control(last_block, cache);
                }
            }
        }
    }

    let base_max = config.max_tokens.unwrap_or(4096);
    let mut max_tokens = base_max;

    let mut body = serde_json::json!({ "model": model });
    body["messages"] = serde_json::Value::Array(content);
    body["max_tokens"] = max_tokens.into();

    if let Some(mut sys_block) = system_content.as_deref().and_then(anthropic_text_block) {
        if cache.anthropic_markers {
            stamp_cache_control(&mut sys_block, cache);
        }
        body["system"] = serde_json::json!([sys_block]);
    }
    if !api_tools.is_empty() {
        let mut tools_arr = api_tools;
        if cache.anthropic_markers {
            if let Some(last) = tools_arr.last_mut() {
                stamp_cache_control(last, cache);
            }
        }
        body["tools"] = serde_json::Value::Array(tools_arr);
    }

    debug_assert!(
        count_cache_breakpoints(&body) <= 4,
        "anthropic request exceeds 4 cache_control breakpoints"
    );
    if let Some(v) = config.temperature {
        body["temperature"] = serde_json::json!(v);
    }
    if let Some(v) = config.top_p {
        body["top_p"] = serde_json::json!(v);
    }

    if effort != ReasoningEffort::Off {
        if supports_adaptive_thinking(model) {
            body["thinking"] = serde_json::json!({
                "type": "adaptive",
                "display": "summarized",
            });
            body["output_config"] = serde_json::json!({
                "effort": effort.label(),
            });
        } else {
            // Budget-based thinking for all non-adaptive models (Kimi, older
            // Claude, etc.). Mirrors pi-mono behaviour.
            let budgets = config
                .thinking_budgets
                .unwrap_or_else(default_thinking_budgets);
            let mut budget = budgets.for_effort(effort);
            (max_tokens, budget) = adjust_max_tokens_for_thinking(base_max, budget);
            body["max_tokens"] = serde_json::json!(max_tokens);
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget,
                "display": "summarized",
            });
        }
    }

    body
}

pub fn parse_response(data: &serde_json::Value) -> Result<ParsedResponse, ProviderError> {
    let mut content: Option<String> = None;
    let mut reasoning: Option<String> = None;
    let mut reasoning_parts: Vec<CompletedReasoningPart> = Vec::new();
    let mut reasoning_blocks: Vec<ReasoningBlock> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();

    if let Some(content_blocks) = data["content"].as_array() {
        for block in content_blocks {
            match block["type"].as_str() {
                Some("text") => {
                    let text = block["text"].as_str().unwrap_or_default();
                    match &mut content {
                        Some(c) => c.push_str(text),
                        None => content = Some(text.to_string()),
                    }
                }
                Some("thinking") => {
                    if let Some(text) = block["thinking"].as_str() {
                        match &mut reasoning {
                            Some(r) => r.push_str(text),
                            None => reasoning = Some(text.to_string()),
                        }
                        if !text.is_empty() {
                            reasoning_parts.push(CompletedReasoningPart {
                                kind: ReasoningKind::Raw,
                                content: text.to_string(),
                            });
                        }
                    }
                    reasoning_blocks.push(ReasoningBlock {
                        provider: ReasoningBlock::ANTHROPIC.to_string(),
                        data: block.clone(),
                    });
                }
                Some("redacted_thinking") => {
                    reasoning_blocks.push(ReasoningBlock {
                        provider: ReasoningBlock::ANTHROPIC.to_string(),
                        data: block.clone(),
                    });
                }
                Some("tool_use") => {
                    let id = block["id"].as_str().unwrap_or_default().to_string();
                    let name = block["name"].as_str().unwrap_or_default().to_string();
                    let arguments = block["input"].clone().to_string();
                    tool_calls.push(ToolCall::new(id, FunctionCall { name, arguments }));
                }
                _ => {}
            }
        }
    }

    // Summary mode places thinking in a top-level `thinking` array, not content blocks.
    if reasoning.is_none() {
        if let Some(thinking) = data["thinking"].as_array() {
            for block in thinking {
                if let Some(text) = block["text"].as_str() {
                    match &mut reasoning {
                        Some(r) => r.push_str(text),
                        None => reasoning = Some(text.to_string()),
                    }
                    if !text.is_empty() {
                        reasoning_parts.push(CompletedReasoningPart {
                            kind: ReasoningKind::Summary,
                            content: text.to_string(),
                        });
                    }
                }
            }
        }
    }

    let usage = parse_usage(&data["usage"]);

    let finish_reason = data["stop_reason"].as_str();
    Ok(ParsedResponse {
        ending: ending(finish_reason),
        finish_reason: finish_reason.map(str::to_owned),
        stop_reason: None,
        system_fingerprint: None,
        content,
        reasoning_parts,
        reasoning,
        reasoning_blocks: non_empty_blocks(reasoning_blocks),
        tool_calls,
        usage,
    })
}

/// Streaming accumulator for one thinking content block. Holds the verbatim
/// shape we will replay on the next request - text + signature for normal
/// thinking, opaque `data` for redacted_thinking.
#[derive(Default)]
struct ThinkingAccum {
    text: String,
    signature: Option<String>,
    /// Verbatim payload of a `redacted_thinking` block. When set, this block
    /// is replayed as `{"type":"redacted_thinking", "data": <payload>}`; text
    /// and signature are unused.
    redacted_data: Option<String>,
}

/// Accumulator for one streaming response. Mutated by `apply_sse_event`.
#[derive(Default)]
pub(crate) struct StreamState {
    content: String,
    reasoning: String,
    /// content block index -> verbatim thinking block, replayed on next turn.
    thinking_blocks: BTreeMap<usize, ThinkingAccum>,
    /// Tool calls by content block index.
    tool_calls: BTreeMap<usize, ToolCallDraft>,
    initial_tool_inputs: HashMap<usize, String>,
    usage: TokenUsage,
    saw_message_stop: bool,
    finish_reason: Option<String>,
    invalid_tool_metadata: bool,
}

impl StreamState {
    fn finalize(self) -> ParsedResponse {
        let reasoning_blocks: Vec<ReasoningBlock> = self
            .thinking_blocks
            .into_values()
            .map(|t| ReasoningBlock {
                provider: ReasoningBlock::ANTHROPIC.to_string(),
                data: match t.redacted_data {
                    Some(d) => serde_json::json!({"type": "redacted_thinking", "data": d}),
                    None => {
                        let mut obj = serde_json::json!({
                            "type": "thinking",
                            "thinking": t.text,
                        });
                        if let Some(sig) = t.signature {
                            obj["signature"] = serde_json::Value::String(sig);
                        }
                        obj
                    }
                },
            })
            .collect();
        ParsedResponse {
            ending: ending(self.finish_reason.as_deref()),
            finish_reason: self.finish_reason,
            stop_reason: None,
            system_fingerprint: None,
            content: non_empty(self.content),
            reasoning: non_empty(self.reasoning),
            reasoning_parts: Vec::new(),
            reasoning_blocks: non_empty_blocks(reasoning_blocks),
            tool_calls: self.tool_calls.into_values().map(Into::into).collect(),
            usage: self.usage,
        }
    }
}

fn ending(stop_reason: Option<&str>) -> Ending {
    match stop_reason {
        Some("tool_use") => Ending::ToolCalls,
        Some("max_tokens") => Ending::OutputLimit,
        Some("model_context_window_exceeded") => Ending::ContextWindow,
        _ => Ending::Complete,
    }
}

impl StreamState {
    pub(crate) fn apply(
        &mut self,
        event: &sse::Event,
        on_delta: &mut dyn FnMut(ProviderStreamEvent),
    ) -> Result<(), ProviderError> {
        let ev = parse_stream_event(event)?;
        apply_sse_event(self, &ev, on_delta);
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<ParsedResponse, ProviderError> {
        if !self.saw_message_stop {
            return Err(ProviderError::InvalidResponse(
                "stream ended without message_stop".into(),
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
        let parsed = self.finalize();
        parsed.validate()?;
        Ok(parsed)
    }
}

fn stream_error(value: &serde_json::Value) -> ProviderError {
    let error = value
        .get("error")
        .filter(|error| !error.is_null())
        .unwrap_or(value);
    match error["type"].as_str() {
        Some("rate_limit_error") => ProviderError::RateLimited { resets_at: None },
        Some("authentication_error") => {
            ProviderError::Auth("upstream error event: authentication_error".into())
        }
        Some("permission_error") => {
            ProviderError::Auth("upstream error event: permission_error".into())
        }
        Some("not_found_error") => {
            ProviderError::NotFound("upstream error event: not_found_error".into())
        }
        Some("overloaded_error" | "api_error") => ProviderError::Server {
            status: 0,
            body: "upstream error event".into(),
        },
        _ => ProviderError::InvalidResponse("upstream error event".into()),
    }
}

fn parse_stream_event(event: &sse::Event) -> Result<serde_json::Value, ProviderError> {
    if event.name == "error" {
        let value = serde_json::from_slice(&event.data).unwrap_or_default();
        return Err(stream_error(&value));
    }
    let value = event.json()?;
    check_stream_error(&value)?;
    Ok(value)
}

fn check_stream_error(value: &serde_json::Value) -> Result<(), ProviderError> {
    if value["type"].as_str() == Some("error")
        || value.get("error").is_some_and(|error| !error.is_null())
    {
        return Err(stream_error(value));
    }
    Ok(())
}

/// Apply one SSE event to the accumulator. Pure (modulo `on_delta`).
fn apply_sse_event(
    state: &mut StreamState,
    ev: &serde_json::Value,
    on_delta: &mut dyn FnMut(ProviderStreamEvent),
) {
    let event_type = ev["type"].as_str().unwrap_or("");

    match event_type {
        "message_start" => {
            if let Some(u) = ev.get("message").and_then(|m| m.get("usage")) {
                state.usage = parse_usage(u);
            }
        }
        "content_block_start" => {
            if ev["content_block"]["type"].as_str() == Some("tool_use")
                && ev["index"].as_u64().is_none()
            {
                state.invalid_tool_metadata = true;
            }
            if let Some(idx) = ev["index"].as_u64() {
                if let Some(cb) = ev.get("content_block") {
                    match cb["type"].as_str() {
                        Some("tool_use") => {
                            let stream_id = idx.to_string();
                            if let Some(input) = cb.get("input") {
                                state
                                    .initial_tool_inputs
                                    .insert(idx as usize, input.to_string());
                            }
                            let mut draft = ToolCallDraft::default();
                            draft.fill(
                                cb["id"].as_str().unwrap_or_default(),
                                cb["name"].as_str().unwrap_or_default(),
                            );
                            on_delta(draft.started(&stream_id));
                            state.tool_calls.insert(idx as usize, draft);
                        }
                        Some("thinking") => {
                            // Initial `thinking` field may already carry partial
                            // text; signature arrives via signature_delta.
                            let initial = cb["thinking"].as_str().unwrap_or("").to_string();
                            state.thinking_blocks.insert(
                                idx as usize,
                                ThinkingAccum {
                                    text: initial.clone(),
                                    ..Default::default()
                                },
                            );
                            let stream_id = idx.to_string();
                            on_delta(ProviderStreamEvent::Reasoning(
                                ReasoningStreamEvent::PartStarted {
                                    item_id: &stream_id,
                                    part_index: 0,
                                    kind: ReasoningKind::Raw,
                                },
                            ));
                            if !initial.is_empty() {
                                state.reasoning.push_str(&initial);
                                on_delta(ProviderStreamEvent::Reasoning(
                                    ReasoningStreamEvent::Delta {
                                        item_id: &stream_id,
                                        part_index: 0,
                                        kind: ReasoningKind::Raw,
                                        delta: &initial,
                                    },
                                ));
                            }
                        }
                        Some("redacted_thinking") => {
                            let data = cb["data"].as_str().unwrap_or("").to_string();
                            state.thinking_blocks.insert(
                                idx as usize,
                                ThinkingAccum {
                                    redacted_data: Some(data),
                                    ..Default::default()
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        "content_block_delta" => {
            if let Some(delta) = ev.get("delta") {
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str() {
                            if !text.is_empty() {
                                state.content.push_str(text);
                                on_delta(ProviderStreamEvent::TextDelta(text));
                            }
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta["thinking"].as_str() {
                            if !text.is_empty() {
                                state.reasoning.push_str(text);
                                if let Some(idx) = ev["index"].as_u64() {
                                    let entry =
                                        state.thinking_blocks.entry(idx as usize).or_default();
                                    entry.text.push_str(text);
                                }
                                let stream_id = ev["index"].as_u64().unwrap_or(0).to_string();
                                on_delta(ProviderStreamEvent::Reasoning(
                                    ReasoningStreamEvent::Delta {
                                        item_id: &stream_id,
                                        part_index: 0,
                                        kind: ReasoningKind::Raw,
                                        delta: text,
                                    },
                                ));
                            }
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(sig) = delta["signature"].as_str() {
                            if !sig.is_empty() {
                                if let Some(idx) = ev["index"].as_u64() {
                                    let entry =
                                        state.thinking_blocks.entry(idx as usize).or_default();
                                    match &mut entry.signature {
                                        Some(s) => s.push_str(sig),
                                        None => entry.signature = Some(sig.to_string()),
                                    }
                                }
                            }
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(idx) = ev["index"].as_u64() {
                            if let Some(draft) = state.tool_calls.get_mut(&(idx as usize)) {
                                let partial_json = delta["partial_json"].as_str().unwrap_or("");
                                draft.push_arguments(&idx.to_string(), partial_json, on_delta);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            if let Some(idx) = ev["index"].as_u64() {
                if state.thinking_blocks.contains_key(&(idx as usize)) {
                    let stream_id = idx.to_string();
                    on_delta(ProviderStreamEvent::Reasoning(
                        ReasoningStreamEvent::PartFinished {
                            item_id: &stream_id,
                            part_index: 0,
                            kind: ReasoningKind::Raw,
                            content: None,
                        },
                    ));
                }
            }
        }
        "message_delta" => {
            if let Some(reason) = ev["delta"]["stop_reason"].as_str() {
                state.finish_reason = Some(reason.to_owned());
            }
            if let Some(u) = ev.get("usage") {
                state.usage.completion_tokens = u["output_tokens"].as_u64().map(|n| n as u32);
                if state.usage.prompt_tokens.is_none() {
                    state.usage.prompt_tokens = u["input_tokens"].as_u64().map(|n| n as u32);
                }
                state.usage.context_tokens = context_tokens_from_usage(&state.usage);
            }
        }
        "message_stop" => {
            for (idx, draft) in &mut state.tool_calls {
                if draft.arguments.is_empty() {
                    if let Some(input) = state.initial_tool_inputs.remove(idx) {
                        draft.arguments = input;
                    }
                }
                draft.finish(&idx.to_string(), on_delta);
            }
            state.saw_message_stop = true;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FunctionSchema;
    use crate::ToolCallStreamEvent;
    use protocol::{Content, ContentPart, FunctionCall, Message, Role, ToolCall};
    use serde_json::json;

    fn parse_stream_events<'a>(
        events: impl IntoIterator<Item = &'a serde_json::Value>,
        on_delta: &mut dyn FnMut(ProviderStreamEvent),
    ) -> Result<ParsedResponse, ProviderError> {
        crate::stream::parse_events(crate::WireApi::AnthropicMessages, events, on_delta)
    }

    #[test]
    fn malformed_stream_batch_preserves_finish_reason_and_usage() {
        for invalid in [
            json!({"type": "content_block_start", "content_block": {"type": "tool_use", "id": "bad", "name": "test"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "bad", "name": ""}}),
        ] {
            let events = [
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 7}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "valid", "name": "test"}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
                invalid,
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 4}}),
                json!({"type": "message_stop"}),
            ];
            let error =
                parse_stream_events(&events, &mut |_| {}).expect_err("invalid batch must fail");
            assert!(
                matches!(error, ProviderError::MalformedResponse { finish_reason, usage, .. }
                if finish_reason.as_deref() == Some("tool_use") && usage.prompt_tokens == Some(7) && usage.completion_tokens == Some(4))
            );
        }
    }

    #[test]
    fn stream_uses_reported_initial_input_only_without_argument_deltas() {
        for (input, delta, expected) in [
            (json!({}), None, Some("{}")),
            (json!({"value": 1}), None, Some("{\"value\":1}")),
            (json!({}), Some("{\"value\":2}"), Some("{\"value\":2}")),
            (json!([]), None, None),
            (json!({}), Some("{"), None),
        ] {
            let mut events = vec![json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "call", "name": "test", "input": input}})];
            if let Some(delta) = delta {
                events.push(json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": delta}}));
            }
            events.push(json!({"type": "message_stop"}));
            let mut finished = String::new();
            let parsed = parse_stream_events(&events, &mut |event| {
                if let ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Finished {
                    arguments,
                    ..
                }) = event
                {
                    finished = arguments.to_owned();
                }
            });
            match expected {
                Some(expected) => {
                    let parsed = parsed.unwrap();
                    assert_eq!(parsed.tool_calls[0].function.arguments, expected);
                    assert_eq!(finished, expected);
                }
                None => assert!(matches!(
                    parsed,
                    Err(ProviderError::MalformedResponse { .. })
                )),
            }
        }
    }

    #[test]
    fn malformed_batch_preserves_native_stop_reason() {
        let parsed = parse_response(&json!({
            "content": [{"type": "tool_use", "id": "call", "name": "test", "input": ["private-argument"]}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 7, "output_tokens": 4}
        })).unwrap();
        let error = parsed.validate().unwrap_err();
        assert!(!format!("{error:?}").contains("private-argument"));
        assert!(
            matches!(error, ProviderError::MalformedResponse { finish_reason, usage, .. }
            if finish_reason.as_deref() == Some("tool_use") && usage.prompt_tokens == Some(7) && usage.completion_tokens == Some(4))
        );
    }

    fn cfg() -> ModelConfig {
        ModelConfig::default()
    }

    fn media_cfg() -> ModelConfig {
        ModelConfig {
            input_modalities: Some(vec!["text".into(), "image".into(), "pdf".into()]),
            ..ModelConfig::default()
        }
    }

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

    fn assistant_calls(content: Option<&str>, calls: Vec<ToolCall>) -> Message {
        Message {
            role: Role::Assistant,
            content: content.map(|text| Content::Text(text.into())),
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

    #[test]
    fn sse_tool_call_streams_lifecycle_events() {
        let mut state = StreamState::default();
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
                "type": "content_block_start",
                "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "bash"},
            }),
            &mut on_delta,
        );
        apply_sse_event(
            &mut state,
            &json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"command\":"},
            }),
            &mut on_delta,
        );
        apply_sse_event(
            &mut state,
            &json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "\"echo hi\"}"},
            }),
            &mut on_delta,
        );
        apply_sse_event(&mut state, &json!({"type": "message_stop"}), &mut on_delta);

        assert_eq!(
            got,
            vec![
                "start:2:Some(\"toolu_1\"):Some(\"bash\")",
                r#"delta:2:Some("toolu_1"):Some("bash"):{"command":"#,
                r#"delta:2:Some("toolu_1"):Some("bash"):"echo hi"}"#,
                "finish:2:toolu_1:bash:{\"command\":\"echo hi\"}",
            ]
        );
    }

    #[test]
    fn adaptive_thinking_is_limited_to_opus_and_sonnet_4_6() {
        assert!(supports_adaptive_thinking("claude-opus-4-6"));
        assert!(supports_adaptive_thinking("claude-sonnet-4-6"));
        assert!(!supports_adaptive_thinking("claude-opus-3-5"));
        assert!(!supports_adaptive_thinking("claude-haiku-4-5"));
    }

    #[test]
    fn parse_cache_write_tokens_prefers_top_level_then_sums_ephemeral() {
        let ephemeral = |a, b| {
            json!({"cache_creation": {
                "ephemeral_5m_input_tokens": a,
                "ephemeral_1h_input_tokens": b,
            }})
        };
        assert_eq!(
            parse_cache_write_tokens(&json!({"cache_creation_input_tokens": 42})),
            Some(42)
        );
        assert_eq!(parse_cache_write_tokens(&ephemeral(10, 5)), Some(15));
        assert_eq!(parse_cache_write_tokens(&ephemeral(0, 0)), None);
        assert_eq!(parse_cache_write_tokens(&json!({})), None);
    }

    // ---- build_body ----

    #[test]
    fn build_body_serializes_captured_tool_result_image() {
        let tool =
            Message::tool("toolu_1".into(), "image file attached", false).with_attachments(vec![
                ToolAttachment::from_base64(
                    ToolAttachmentModality::Image,
                    "image/png",
                    "iVBORw0KGgppbWFnZS1ieXRlcw==",
                    Some("tiny.png".into()),
                ),
            ]);
        let body = build_body(
            &[
                assistant_calls(
                    None,
                    vec![ToolCall::new(
                        "toolu_1".into(),
                        FunctionCall {
                            name: "read_file".into(),
                            arguments: "{}".into(),
                        },
                    )],
                ),
                tool,
            ],
            &[],
            "m",
            ReasoningEffort::Off,
            &media_cfg(),
            &CacheConfig::default(),
        );
        let result_content = &body["messages"][1]["content"][0]["content"];
        assert_eq!(result_content[0]["type"], "text");
        assert_eq!(result_content[1]["type"], "image");
        assert_eq!(result_content[1]["source"]["media_type"], "image/png");
        assert_eq!(result_content[1]["source"]["type"], "base64");
    }

    #[tokio::test]
    async fn fit_images_scales_user_and_tool_result_images() {
        let wide = crate::image_fit::tests::flat(IMAGE_LIMITS.side + 1, 1);
        let small = crate::image_fit::tests::flat(1, 1);
        let image = |data: &str| json!({"type": "image", "source": anthropic_base64_image("image/png", data)});
        let linked =
            json!({"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}});
        let body = json!({"messages": [
            {"role": "user", "content": [image(&wide), image(&small), linked.clone()]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a", "content": [image(&wide)]},
                {"type": "tool_result", "tool_use_id": "b", "content": "text"},
            ]},
        ]});

        let fitted = fit_images(body.clone(), &ImageFitter::default()).await;

        let user = &fitted["messages"][0]["content"];
        let result = &fitted["messages"][1]["content"];
        assert_ne!(user[0]["source"]["data"], wide);
        assert_eq!(result[0]["content"][0], user[0]);
        assert_eq!(user[1], image(&small));
        assert_eq!(user[2], linked);
        assert_eq!(result[1], body["messages"][1]["content"][1]);
    }

    #[test]
    fn build_body_serializes_captured_tool_result_pdf() {
        let tool =
            Message::tool("toolu_1".into(), "pdf file attached", false).with_attachments(vec![
                ToolAttachment::from_base64(
                    ToolAttachmentModality::Pdf,
                    "application/pdf",
                    "JVBERi0xLjQ=",
                    None,
                ),
            ]);
        let body = build_body(
            &[tool],
            &[],
            "m",
            ReasoningEffort::Off,
            &media_cfg(),
            &CacheConfig::default(),
        );

        let result_content = &body["messages"][0]["content"][0]["content"];
        assert_eq!(result_content[1]["type"], "document");
        assert_eq!(result_content[1]["source"]["media_type"], "application/pdf");
        assert_eq!(result_content[1]["source"]["data"], "JVBERi0xLjQ=");
    }

    #[test]
    fn build_body_joins_multiple_system_messages_with_double_newline() {
        let body = build_body(
            &[system("first"), system("second"), user("hi")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["system"][0]["type"], "text");
        assert_eq!(body["system"][0]["text"], "first\n\nsecond");
    }

    #[test]
    fn build_body_omits_system_field_when_no_system_text() {
        for messages in [vec![user("hi")], vec![system(""), system(" "), user("hi")]] {
            let body = build_body(
                &messages,
                &[],
                "m",
                ReasoningEffort::Off,
                &cfg(),
                &CacheConfig::default(),
            );
            assert!(body.get("system").is_none());
        }
    }

    // ---- cache_control ----

    fn cache_on() -> CacheConfig {
        CacheConfig {
            anthropic_markers: true,
            ttl_long: false,
            prompt_cache_key: None,
        }
    }

    fn cache_on_long() -> CacheConfig {
        CacheConfig {
            anthropic_markers: true,
            ttl_long: true,
            prompt_cache_key: None,
        }
    }

    #[test]
    fn cache_stamps_system_tools_and_last_user() {
        let tools = vec![
            ToolDefinition::new(FunctionSchema {
                name: "a".into(),
                description: "first tool".into(),
                parameters: json!({"type": "object"}),
            }),
            ToolDefinition::new(FunctionSchema {
                name: "b".into(),
                description: "second tool".into(),
                parameters: json!({"type": "object"}),
            }),
        ];
        let body = build_body(
            &[system("sys"), user("u1"), assistant_text("a1"), user("u2")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        // System: last (only) block has the marker.
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Tools: only the LAST tool is marked.
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Messages: only the last user message's last block is marked.
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        assert!(body["messages"][1]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Exactly three markers; well under the 4-cap.
        assert_eq!(count_cache_breakpoints(&body), 3);
    }

    #[test]
    fn cache_disabled_emits_no_markers() {
        let tools = vec![ToolDefinition::new(FunctionSchema {
            name: "a".into(),
            description: "tool".into(),
            parameters: json!({"type": "object"}),
        })];
        let body = build_body(
            &[system("sys"), user("hi")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(count_cache_breakpoints(&body), 0);
    }

    #[test]
    fn cache_ttl_long_emits_1h() {
        let body = build_body(
            &[system("sys"), user("hi")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on_long(),
        );
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn build_body_is_deterministic() {
        // Cache hits depend on byte-stable prefixes. Re-running build_body
        // with identical inputs must produce identical JSON.
        let tools = vec![
            ToolDefinition::new(FunctionSchema {
                name: "alpha".into(),
                description: "first".into(),
                parameters: json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            }),
            ToolDefinition::new(FunctionSchema {
                name: "beta".into(),
                description: "second".into(),
                parameters: json!({"type": "object"}),
            }),
        ];
        let msgs = vec![system("sys"), user("u1"), assistant_text("a1"), user("u2")];
        let a = build_body(
            &msgs,
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let b = build_body(
            &msgs,
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            "build_body must be byte-deterministic for identical inputs"
        );
    }

    #[test]
    fn cache_marks_only_last_user_when_multiple_users() {
        let body = build_body(
            &[
                user("first"),
                assistant_text("ack"),
                user("second"),
                assistant_text("ack2"),
                user("third"),
            ],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        // No system, no tools - only the last user counts.
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        assert!(body["messages"][2]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(
            body["messages"][4]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(count_cache_breakpoints(&body), 1);
    }

    #[test]
    fn build_body_preserves_user_image_parts() {
        let msg = Message {
            role: Role::User,
            content: Some(Content::Parts(vec![
                ContentPart::Text {
                    text: "look".into(),
                },
                ContentPart::ImageUrl {
                    url: "data:image/png;base64,abc123".into(),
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
        let body = build_body(
            &[msg],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0], json!({"type": "text", "text": "look"}));
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "abc123");
    }

    #[test]
    fn build_body_emits_user_message_with_text_content() {
        let body = build_body(
            &[user("hello")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let msg = &body["messages"][0];
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"][0]["type"], "text");
        assert_eq!(msg["content"][0]["text"], "hello");
        assert!(msg["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn thinking_replays_tool_turns_with_anthropic_reasoning_blocks() {
        let call = ToolCall::new(
            "call_1".into(),
            FunctionCall {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        );
        let assistant = Message::assistant_with_reasoning(
            None,
            Some("thought".into()),
            Some(vec![ReasoningBlock {
                provider: ReasoningBlock::ANTHROPIC.into(),
                data: json!({
                    "type": "thinking",
                    "thinking": "thought",
                    "signature": "sig",
                }),
            }]),
            Some(vec![call]),
        );
        let body = build_body(
            &[
                user("run it"),
                assistant,
                tool_msg(Some("call_1"), "done"),
                user("next"),
            ],
            &[],
            "claude-sonnet-4-5",
            ReasoningEffort::Low,
            &cfg(),
            &CacheConfig::default(),
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "thinking");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn build_body_leaves_out_whitespace_only_text_blocks() {
        let call = ToolCall::new(
            "call_1".into(),
            FunctionCall {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        );
        let assistant = Message::assistant_with_reasoning(
            Some(protocol::Content::text("\n\n")),
            None,
            None,
            Some(vec![call]),
        );
        let body = build_body(
            &[
                user("run it"),
                assistant,
                tool_msg(Some("call_1"), "done"),
                user("  "),
            ],
            &[],
            "claude-sonnet-4-5",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        let blocks = messages[1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "tool_use");
    }

    #[test]
    fn build_body_assistant_text_emits_text_block() {
        let body = build_body(
            &[assistant_text("yo")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let msg = &body["messages"][0];
        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["content"][0]["type"], "text");
        assert_eq!(msg["content"][0]["text"], "yo");
    }

    #[test]
    fn build_body_assistant_tool_calls_parsed_as_input_object() {
        let calls = vec![ToolCall::new(
            "id-1".into(),
            FunctionCall {
                name: "search".into(),
                arguments: r#"{"q":"rust"}"#.into(),
            },
        )];
        let body = build_body(
            &[assistant_calls(None, calls)],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let block = &body["messages"][0]["content"][0];
        assert_eq!(block["type"], "tool_use");
        assert_eq!(block["id"], "id-1");
        assert_eq!(block["name"], "search");
        assert_eq!(block["input"]["q"], "rust");
    }

    #[test]
    fn build_body_assistant_invalid_argument_json_defaults_to_empty_object() {
        let calls = vec![ToolCall::new(
            "id".into(),
            FunctionCall {
                name: "n".into(),
                arguments: "not json".into(),
            },
        )];
        let body = build_body(
            &[assistant_calls(None, calls)],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let block = &body["messages"][0]["content"][0];
        assert!(block["input"].is_object());
        assert!(block["input"].as_object().unwrap().is_empty());
    }

    #[test]
    fn build_body_tool_message_emits_user_role_tool_result_block() {
        let body = build_body(
            &[tool_msg(Some("call-7"), "result body")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let msg = &body["messages"][0];
        assert_eq!(msg["role"], "user");
        let block = &msg["content"][0];
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], "call-7");
        assert_eq!(block["content"], "result body");
    }

    #[test]
    fn build_body_tool_message_without_call_id_uses_empty_string() {
        let body = build_body(
            &[tool_msg(None, "x")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["messages"][0]["content"][0]["tool_use_id"], "");
    }

    #[test]
    fn build_body_serializes_tools_with_input_schema() {
        let tools = vec![ToolDefinition::new(FunctionSchema {
            name: "f".into(),
            description: "d".into(),
            parameters: json!({"type":"object"}),
        })];
        let body = build_body(
            &[user("hi")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let t = &body["tools"][0];
        assert_eq!(t["name"], "f");
        assert_eq!(t["description"], "d");
        assert_eq!(t["input_schema"]["type"], "object");
    }

    #[test]
    fn build_body_sets_temperature_and_top_p_when_provided() {
        let mut c = cfg();
        c.temperature = Some(0.4);
        c.top_p = Some(0.8);
        let body = build_body(
            &[user("hi")],
            &[],
            "m",
            ReasoningEffort::Off,
            &c,
            &CacheConfig::default(),
        );
        assert_eq!(body["temperature"], 0.4);
        assert_eq!(body["top_p"], 0.8);
    }

    #[test]
    fn build_body_emits_thinking_and_output_config_for_adaptive_model_with_effort() {
        let body = build_body(
            &[user("hi")],
            &[],
            "claude-sonnet-4-6",
            ReasoningEffort::High,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(
            body["output_config"]["effort"],
            ReasoningEffort::High.label()
        );
    }

    #[test]
    fn build_body_emits_budget_thinking_for_non_adaptive_models_with_effort() {
        let body = build_body(
            &[user("hi")],
            &[],
            "claude-haiku-4-5",
            ReasoningEffort::High,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert!(body["thinking"]["budget_tokens"].as_u64().unwrap() > 0);
    }

    #[test]
    fn build_body_bumps_max_tokens_for_budget_thinking() {
        let body = build_body(
            &[user("hi")],
            &[],
            "kimi-for-coding",
            ReasoningEffort::High,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 16384);
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["max_tokens"], 4096 + 16384);
    }

    #[test]
    fn build_body_omits_thinking_when_effort_is_off() {
        let body = build_body(
            &[user("hi")],
            &[],
            "claude-sonnet-4-6",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn build_body_sets_default_max_tokens() {
        let body = build_body(
            &[user("hi")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        assert_eq!(body["max_tokens"], 4096);
    }

    // ---- parse_response ----

    #[test]
    fn stop_reasons_end_the_reply_in_shared_terms() {
        for (stop_reason, ending) in [
            ("end_turn", Ending::Complete),
            ("max_tokens", Ending::OutputLimit),
            ("model_context_window_exceeded", Ending::ContextWindow),
        ] {
            let v =
                json!({"content": [{"type": "text", "text": "cut"}], "stop_reason": stop_reason});
            assert_eq!(parse_response(&v).unwrap().ending, ending, "{stop_reason}");
        }
    }

    #[test]
    fn parse_response_concatenates_text_blocks() {
        let v = json!({"content": [
            {"type": "text", "text": "foo "},
            {"type": "text", "text": "bar"},
        ]});
        let r = parse_response(&v).unwrap();
        assert_eq!(r.content.as_deref(), Some("foo bar"));
    }

    #[test]
    fn parse_response_extracts_thinking_blocks_into_reasoning() {
        let v = json!({"content": [
            {"type": "thinking", "thinking": "ponder"},
            {"type": "thinking", "thinking": "ing"},
        ]});
        let r = parse_response(&v).unwrap();
        assert_eq!(r.reasoning.as_deref(), Some("pondering"));
        assert_eq!(
            r.reasoning_parts,
            vec![
                CompletedReasoningPart {
                    kind: ReasoningKind::Raw,
                    content: "ponder".into(),
                },
                CompletedReasoningPart {
                    kind: ReasoningKind::Raw,
                    content: "ing".into(),
                },
            ]
        );
    }

    #[test]
    fn parse_response_uses_top_level_thinking_when_content_blocks_lack_it() {
        let v = json!({
            "content": [{"type": "text", "text": "hi"}],
            "thinking": [{"text": "summary one"}, {"text": "summary two"}],
        });
        let r = parse_response(&v).unwrap();
        assert_eq!(r.reasoning.as_deref(), Some("summary onesummary two"));
        assert_eq!(
            r.reasoning_parts,
            vec![
                CompletedReasoningPart {
                    kind: ReasoningKind::Summary,
                    content: "summary one".into(),
                },
                CompletedReasoningPart {
                    kind: ReasoningKind::Summary,
                    content: "summary two".into(),
                },
            ]
        );
    }

    #[test]
    fn parse_response_extracts_tool_use_blocks() {
        let v = json!({"content": [
            {"type": "tool_use", "id": "id-1", "name": "f", "input": {"q":"x"}}
        ]});
        let r = parse_response(&v).unwrap();
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].id, "id-1");
        assert_eq!(r.tool_calls[0].function.name, "f");
        // input is serialized via Value::to_string - no spaces in JSON.
        assert!(r.tool_calls[0].function.arguments.contains("\"q\":\"x\""));
    }

    #[test]
    fn parse_response_ignores_unknown_block_types() {
        let v = json!({"content": [{"type":"weird"}]});
        let r = parse_response(&v).unwrap();
        assert!(r.content.is_none());
    }

    #[test]
    fn parse_response_propagates_usage_fields() {
        let v = json!({"usage": {
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": 2,
        }});
        let r = parse_response(&v).unwrap();
        assert_eq!(r.usage.context_tokens, Some(20));
        assert_eq!(r.usage.prompt_tokens, Some(10));
        assert_eq!(r.usage.completion_tokens, Some(5));
        assert_eq!(r.usage.cache_read_tokens, Some(3));
        assert_eq!(r.usage.cache_write_tokens, Some(2));
    }

    // ---- apply_sse_event ----

    fn step(state: &mut StreamState, ev: serde_json::Value) {
        apply_sse_event(state, &ev, &mut |_| {});
    }

    #[test]
    fn sse_message_start_seeds_usage_input_and_cache_fields() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "message_start",
                "message": {"usage": {
                    "input_tokens": 11,
                    "cache_read_input_tokens": 4,
                    "cache_creation_input_tokens": 7,
                }}
            }),
        );
        assert_eq!(state.usage.prompt_tokens, Some(11));
        assert_eq!(state.usage.cache_read_tokens, Some(4));
        assert_eq!(state.usage.cache_write_tokens, Some(7));
        assert_eq!(state.usage.context_tokens, Some(22));
    }

    #[test]
    fn sse_content_block_start_registers_tool_use_by_index() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_start",
                "index": 3,
                "content_block": {"type":"tool_use", "id":"id3", "name":"f"}
            }),
        );
        let entry = state.tool_calls.get(&3).unwrap();
        assert_eq!(entry.call_id, "id3");
        assert_eq!(entry.name, "f");
        assert_eq!(entry.arguments, "");
    }

    #[test]
    fn sse_content_block_start_ignored_for_non_tool_use_blocks() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type":"text"}
            }),
        );
        assert!(state.tool_calls.is_empty());
    }

    #[test]
    fn sse_text_delta_appends_to_content_and_streams() {
        let mut state = StreamState::default();
        let mut got: Vec<String> = Vec::new();
        apply_sse_event(
            &mut state,
            &json!({"type":"content_block_delta", "delta":{"type":"text_delta","text":"hi"}}),
            &mut |d| {
                if let ProviderStreamEvent::TextDelta(t) = d {
                    got.push(t.into())
                }
            },
        );
        assert_eq!(state.content, "hi");
        assert_eq!(got, vec!["hi"]);
    }

    #[test]
    fn sse_empty_text_delta_does_not_emit_or_append() {
        let mut state = StreamState::default();
        let mut called = false;
        apply_sse_event(
            &mut state,
            &json!({"type":"content_block_delta", "delta":{"type":"text_delta","text":""}}),
            &mut |_| called = true,
        );
        assert!(state.content.is_empty());
        assert!(!called);
    }

    #[test]
    fn sse_thinking_delta_appends_to_reasoning_and_streams() {
        let mut state = StreamState::default();
        let mut got: Vec<String> = Vec::new();
        apply_sse_event(
            &mut state,
            &json!({"type":"content_block_delta", "delta":{"type":"thinking_delta","thinking":"why"}}),
            &mut |d| {
                if let ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta {
                    delta, ..
                }) = d
                {
                    got.push(delta.into())
                }
            },
        );
        assert_eq!(state.reasoning, "why");
        assert_eq!(got, vec!["why"]);
    }

    #[test]
    fn sse_input_json_delta_appends_to_matching_tool_call_args() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type":"tool_use", "id":"i", "name":"n"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type":"input_json_delta", "partial_json":"{\"a\":"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type":"input_json_delta", "partial_json":"1}"}
            }),
        );
        let r = state.finalize();
        assert_eq!(r.tool_calls[0].function.arguments, "{\"a\":1}");
    }

    #[test]
    fn sse_input_json_delta_ignored_when_no_matching_index() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 9,
                "delta": {"type":"input_json_delta", "partial_json":"x"}
            }),
        );
        assert!(state.tool_calls.is_empty());
    }

    #[test]
    fn sse_unknown_delta_type_ignored() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "delta": {"type":"weird"}
            }),
        );
        // No effect.
        assert!(state.content.is_empty());
    }

    #[test]
    fn sse_message_delta_sets_completion_tokens() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "message_delta",
                "usage": {"output_tokens": 12}
            }),
        );
        assert_eq!(state.usage.completion_tokens, Some(12));
        // No input_tokens in this event, so context is just completion.
        assert_eq!(state.usage.context_tokens, Some(12));
    }

    #[test]
    fn sse_message_delta_fills_prompt_tokens_only_if_unset() {
        let mut state = StreamState::default();
        state.usage.prompt_tokens = Some(99);
        step(
            &mut state,
            json!({
                "type": "message_delta",
                "usage": {"input_tokens": 5, "output_tokens": 1}
            }),
        );
        // prompt_tokens stays at 99 because message_start already populated it.
        assert_eq!(state.usage.prompt_tokens, Some(99));
        // context_tokens = 99 (prompt) + 1 (completion); no cache fields set.
        assert_eq!(state.usage.context_tokens, Some(100));

        let mut state2 = StreamState::default();
        step(
            &mut state2,
            json!({
                "type": "message_delta",
                "usage": {"input_tokens": 5, "output_tokens": 1}
            }),
        );
        assert_eq!(state2.usage.prompt_tokens, Some(5));
        assert_eq!(state2.usage.context_tokens, Some(6));
    }

    #[test]
    fn sse_unknown_event_type_is_noop() {
        let mut state = StreamState::default();
        step(&mut state, json!({"type":"who_knows"}));
        assert!(state.content.is_empty());
        assert!(state.tool_calls.is_empty());
    }

    // ---- finalize ----

    #[test]
    fn finalize_returns_tool_calls_sorted_by_index() {
        let mut state = StreamState::default();
        state.tool_calls.insert(
            2,
            ToolCallDraft {
                call_id: "b".into(),
                name: "B".into(),
                arguments: "{}".into(),
            },
        );
        state.tool_calls.insert(
            0,
            ToolCallDraft {
                call_id: "a".into(),
                name: "A".into(),
                arguments: "{}".into(),
            },
        );
        state.tool_calls.insert(
            1,
            ToolCallDraft {
                call_id: "c".into(),
                name: "C".into(),
                arguments: "{}".into(),
            },
        );
        let r = state.finalize();
        let names: Vec<_> = r
            .tool_calls
            .iter()
            .map(|t| t.function.name.clone())
            .collect();
        assert_eq!(names, vec!["A", "C", "B"]);
    }

    #[test]
    fn finalize_empty_content_and_reasoning_become_none() {
        let r = StreamState::default().finalize();
        assert!(r.content.is_none());
        assert!(r.reasoning.is_none());
        assert!(r.tool_calls.is_empty());
        assert!(r.reasoning_blocks.is_none());
    }

    // ---- reasoning round-trip ----

    #[test]
    fn parse_response_captures_thinking_blocks_with_signature() {
        let v = json!({"content": [
            {"type": "thinking", "thinking": "ponder", "signature": "sig-1"},
            {"type": "text", "text": "answer"},
        ]});
        let r = parse_response(&v).unwrap();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].provider, "anthropic");
        assert_eq!(blocks[0].data["type"], "thinking");
        assert_eq!(blocks[0].data["thinking"], "ponder");
        assert_eq!(blocks[0].data["signature"], "sig-1");
    }

    #[test]
    fn parse_response_captures_redacted_thinking_verbatim() {
        let v = json!({"content": [
            {"type": "redacted_thinking", "data": "opaque-payload"},
            {"type": "text", "text": "answer"},
        ]});
        let r = parse_response(&v).unwrap();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].data["type"], "redacted_thinking");
        assert_eq!(blocks[0].data["data"], "opaque-payload");
    }

    #[test]
    fn sse_thinking_block_captures_signature_via_signature_delta() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "step "}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "one"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig-"}
            }),
        );
        step(
            &mut state,
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "xyz"}
            }),
        );
        let r = state.finalize();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].data["type"], "thinking");
        assert_eq!(blocks[0].data["thinking"], "step one");
        assert_eq!(blocks[0].data["signature"], "sig-xyz");
    }

    #[test]
    fn sse_redacted_thinking_block_finalizes_to_verbatim_data() {
        let mut state = StreamState::default();
        step(
            &mut state,
            json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "redacted_thinking", "data": "ciphertext"}
            }),
        );
        let r = state.finalize();
        let blocks = r.reasoning_blocks.expect("blocks");
        assert_eq!(blocks[0].data["type"], "redacted_thinking");
        assert_eq!(blocks[0].data["data"], "ciphertext");
    }

    #[test]
    fn build_body_prepends_anthropic_reasoning_blocks_before_text_and_tool_use() {
        use protocol::{Content, Message, ReasoningBlock, Role};
        let m = Message {
            role: Role::Assistant,
            content: Some(Content::Text("answer".into())),
            reasoning_content: None,
            reasoning_details: Some(vec![ReasoningBlock {
                provider: ReasoningBlock::ANTHROPIC.to_string(),
                data: json!({"type": "thinking", "thinking": "why", "signature": "s"}),
            }]),
            tool_calls: Some(vec![ToolCall::new(
                "tid".into(),
                FunctionCall {
                    name: "f".into(),
                    arguments: "{}".into(),
                },
            )]),
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_body(
            &[m],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["signature"], "s");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[2]["type"], "tool_use");
    }

    #[test]
    fn build_body_skips_reasoning_blocks_from_other_providers() {
        use protocol::{Content, Message, ReasoningBlock, Role};
        let m = Message {
            role: Role::Assistant,
            content: Some(Content::Text("answer".into())),
            reasoning_content: None,
            reasoning_details: Some(vec![ReasoningBlock {
                provider: ReasoningBlock::OPENAI_RESPONSES.to_string(),
                data: json!({"type": "reasoning", "id": "x"}),
            }]),
            tool_calls: None,
            tool_call_id: None,
            is_error: false,
            tool_metadata: None,
            attachments: Vec::new(),
        };
        let body = build_body(
            &[m],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &CacheConfig::default(),
        );
        let content = &body["messages"][0]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn build_body_preserves_tool_turn_when_thinking_is_enabled_later() {
        let messages = vec![
            user("inspect"),
            assistant_calls(
                None,
                vec![ToolCall::new(
                    "tc1".into(),
                    FunctionCall {
                        name: "read_file".into(),
                        arguments: json!({"path":"a"}).to_string(),
                    },
                )],
            ),
            tool_msg(Some("tc1"), "file contents"),
        ];
        let body = build_body(
            &messages,
            &[],
            "m",
            ReasoningEffort::Low,
            &cfg(),
            &CacheConfig::default(),
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    }

    // ── Cache stability regression tests ─────────────────────────────────
    //
    // These pin the invariants the rest of the codebase relies on for
    // Anthropic prompt-cache reuse. Each test names the scenario, what
    // SHOULD reuse the cache (Stable), and what is expected to invalidate
    // (Invalidated). Drifts here mean cache misses in production.

    fn two_tools() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(FunctionSchema {
                name: "alpha".into(),
                description: "first tool".into(),
                parameters: json!({"type": "object"}),
            }),
            ToolDefinition::new(FunctionSchema {
                name: "beta".into(),
                description: "second tool".into(),
                parameters: json!({"type": "object"}),
            }),
        ]
    }

    /// Strip the moving `cache_control` marker from every block. Anthropic
    /// keys the cache on (model, tools, system, messages-up-to-marker);
    /// the marker itself is the breakpoint, not part of the prefix. Two
    /// requests with identical fields modulo marker placement should hit
    /// the same cache slot.
    fn without_markers(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, val) in map {
                    if k == "cache_control" {
                        continue;
                    }
                    out.insert(k.clone(), without_markers(val));
                }
                serde_json::Value::Object(out)
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(without_markers).collect())
            }
            other => other.clone(),
        }
    }

    /// Stable: a plain follow-up turn. Turn N+1's request appends an
    /// assistant message and a new user message; everything else stays
    /// byte-identical so the moving cache breakpoint on turn N's last
    /// user message still anchors a hit.
    #[test]
    fn cache_prefix_stable_across_consecutive_turns() {
        let tools = two_tools();
        let turn_n = build_body(
            &[system("sys"), user("u1")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let turn_n_plus_1 = build_body(
            &[system("sys"), user("u1"), assistant_text("a1"), user("u2")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );

        // System and tools must be byte-identical: the cached prefix at
        // the system breakpoint depends on both.
        assert_eq!(
            without_markers(&turn_n["system"]),
            without_markers(&turn_n_plus_1["system"]),
            "system bytes drifted between consecutive turns",
        );
        assert_eq!(
            without_markers(&turn_n["tools"]),
            without_markers(&turn_n_plus_1["tools"]),
            "tools bytes drifted between consecutive turns",
        );

        // The first user message must be byte-identical (after stripping
        // the marker on turn N): turn N+1 must reuse the prefix that
        // turn N cached.
        assert_eq!(
            without_markers(&turn_n["messages"][0]),
            without_markers(&turn_n_plus_1["messages"][0]),
            "first user message drifted; cache prefix breaks",
        );
    }

    /// Stable: mode-change synthetic user note appends without disturbing
    /// the system block. The base prompt is mode-agnostic, so flipping
    /// modes only adds a trailing user note - system bytes match.
    #[test]
    fn cache_stable_when_mode_change_appends_user_note() {
        let tools = two_tools();
        let before = build_body(
            &[system("sys"), user("u1")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let after = build_body(
            &[
                system("sys"),
                user("u1"),
                assistant_text("a1"),
                user("[smelt:mode] now in plan mode."),
                user("u2"),
            ],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        assert_eq!(
            without_markers(&before["system"]),
            without_markers(&after["system"]),
        );
        assert_eq!(
            without_markers(&before["tools"]),
            without_markers(&after["tools"]),
        );
    }

    /// Invalidated (expected): editing AGENTS.md / `/reload` produces a
    /// different system prompt. The bytes diverge - by design.
    #[test]
    fn cache_invalidates_when_system_prompt_changes() {
        let before = build_body(
            &[system("sys v1"), user("u")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let after = build_body(
            &[system("sys v2"), user("u")],
            &[],
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        assert_ne!(
            without_markers(&before["system"]),
            without_markers(&after["system"]),
        );
    }

    /// Invalidated (expected): a new plugin tool joins the registry. The
    /// tools array gains an entry; the cached prefix at the system or
    /// tool breakpoint is gone.
    #[test]
    fn cache_invalidates_when_tools_list_grows() {
        let before = build_body(
            &[system("sys"), user("u")],
            &two_tools(),
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let mut more = two_tools();
        more.push(ToolDefinition::new(FunctionSchema {
            name: "gamma".into(),
            description: "third".into(),
            parameters: json!({"type": "object"}),
        }));
        let after = build_body(
            &[system("sys"), user("u")],
            &more,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        assert_ne!(
            without_markers(&before["tools"]),
            without_markers(&after["tools"]),
        );
    }

    /// Invalidated (expected): re-ordering tools rewrites the prefix.
    /// Callers sort tools by name precisely so this doesn't happen
    /// in practice; this test pins the dependency on that sort.
    #[test]
    fn cache_invalidates_when_tools_reorder() {
        let mut a = two_tools();
        let mut b = two_tools();
        b.reverse();
        let before = build_body(
            &[user("u")],
            &a,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let after = build_body(
            &[user("u")],
            &b,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        // Sanity: helpers above produce two distinct tools.
        a.sort_by(|x, y| x.function.name.cmp(&y.function.name));
        b.sort_by(|x, y| x.function.name.cmp(&y.function.name));
        assert_eq!(a.len(), b.len());
        assert_ne!(
            without_markers(&before["tools"]),
            without_markers(&after["tools"]),
            "reordering tools must perturb the prefix (callers sort tools to prevent this)",
        );
    }

    /// Stable: sampling params (temperature, top_p) sit outside the cached
    /// prefix. Tweaking them must not perturb `system`, `tools`, or
    /// `messages` bytes.
    #[test]
    fn cache_stable_when_temperature_changes() {
        let mut cfg_a = cfg();
        cfg_a.temperature = Some(0.2);
        let mut cfg_b = cfg();
        cfg_b.temperature = Some(0.9);
        let a = build_body(
            &[system("sys"), user("u")],
            &two_tools(),
            "m",
            ReasoningEffort::Off,
            &cfg_a,
            &cache_on(),
        );
        let b = build_body(
            &[system("sys"), user("u")],
            &two_tools(),
            "m",
            ReasoningEffort::Off,
            &cfg_b,
            &cache_on(),
        );
        assert_eq!(without_markers(&a["system"]), without_markers(&b["system"]));
        assert_eq!(without_markers(&a["tools"]), without_markers(&b["tools"]));
        assert_eq!(
            without_markers(&a["messages"]),
            without_markers(&b["messages"]),
        );
    }

    /// Stable: an EngineAsk inheriting the session sends the SAME system,
    /// tools, and message prefix as the main turn - only the trailing
    /// instruction differs. The cached prefix up to the last main-turn
    /// user message survives.
    #[test]
    fn cache_inherit_session_reuses_main_turn_prefix() {
        let tools = two_tools();
        let main_turn = build_body(
            &[system("sys"), user("u1"), assistant_text("a1"), user("u2")],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let inherited = build_body(
            &[
                system("sys"),
                user("u1"),
                assistant_text("a1"),
                user("u2"),
                assistant_text("a2"),
                user("Summarize the conversation above as a Markdown document."),
            ],
            &tools,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        // Identical prefix from system through the original last user
        // message. Only the trailing summary instruction is fresh.
        assert_eq!(
            without_markers(&main_turn["system"]),
            without_markers(&inherited["system"]),
        );
        assert_eq!(
            without_markers(&main_turn["tools"]),
            without_markers(&inherited["tools"]),
        );
        for i in 0..main_turn["messages"].as_array().unwrap().len() {
            assert_eq!(
                without_markers(&main_turn["messages"][i]),
                without_markers(&inherited["messages"][i]),
                "inherited request must preserve main-turn message {i}",
            );
        }
    }

    /// Stable: tools registered in any order must reach the provider
    /// sorted by name. Turns and asks both call
    /// `sort_tools_for_cache_stability` before `provider.chat`; this
    /// test pins that helper. A regression that drops the sort would
    /// have the provider see different prefix bytes every time plugin
    /// registration order shifts.
    #[test]
    fn cache_tools_arrive_sorted_by_name_regardless_of_input_order() {
        fn tool(name: &str) -> ToolDefinition {
            ToolDefinition::new(FunctionSchema {
                name: name.into(),
                description: format!("{name} tool"),
                parameters: json!({"type": "object"}),
            })
        }
        let mut shuffled_a = vec![tool("zed"), tool("alpha"), tool("midway")];
        let mut shuffled_b = vec![tool("midway"), tool("zed"), tool("alpha")];
        crate::sort_tools_for_cache_stability(&mut shuffled_a);
        crate::sort_tools_for_cache_stability(&mut shuffled_b);

        // Both orderings collapse to the same body.
        let body_a = build_body(
            &[user("u")],
            &shuffled_a,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        let body_b = build_body(
            &[user("u")],
            &shuffled_b,
            "m",
            ReasoningEffort::Off,
            &cfg(),
            &cache_on(),
        );
        assert_eq!(
            without_markers(&body_a["tools"]),
            without_markers(&body_b["tools"]),
            "sort_tools_for_cache_stability must produce identical output regardless of input order",
        );

        let tool_names: Vec<&str> = body_a["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            tool_names,
            vec!["alpha", "midway", "zed"],
            "tools field must reach the provider in alphabetical order",
        );
    }
}
