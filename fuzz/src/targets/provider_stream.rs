//! Streamed provider responses, parsed by the production stream parser.
//!
//! Each input describes one logical response: reasoning, answer text, tool
//! calls (some malformed), token usage and how the reply ends. It is encoded
//! as a server-sent event stream for each wire API with varied framing
//! (event names, comments, keepalives, CRLF, multi-line data, `[DONE]`),
//! split into random network chunks, and fed to [`StreamParser`]. The parsed
//! response must reproduce the logical one, agree across wires, match the
//! drafts streamed while parsing, and not depend on chunk boundaries.
//!
//! Raw bytes go through every wire's parser as well, for robustness, and a
//! Chat Completions answer with tool-call markup checks the markup fallback.

use crate::arb;
use crate::history::{Args, Json};
use arbitrary::{Arbitrary, Unstructured};
use protocol::{ReasoningBlock, ReasoningKind, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smelt_llm::{
    CancellationToken, CompletedReasoningPart, Ending, ParsedResponse, ProviderError,
    ProviderStreamEvent, ReasoningStreamEvent, StreamParser, ToolCallStreamEvent, WireApi,
};

const WIRES: [WireApi; 3] = [
    WireApi::AnthropicMessages,
    WireApi::OpenAiResponses,
    WireApi::ChatCompletions,
];
const TOOL_NAMES: &[&str] = &["read", "write", "bash", "grep"];
const MAX_CHUNKS: usize = 6;
const MAX_CALLS: usize = 3;
const MARKUP: &[&str] = &[
    "<tool_call>",
    "</tool_call>",
    "{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}",
    "{\"name\": \"bash\", \"arguments\": \"{}\"}",
    "<function=read>",
    "<parameter=path>",
    "</parameter>",
    "<function>",
    "</function>",
    "<arg_key>",
    "</arg_key>",
    "<arg_value>",
    "</arg_value>",
    "\n",
    " ",
];

fn text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    // Tool-call markup in Chat Completions answers is taken as tool calls;
    // the markup check covers that separately.
    Ok(arb::text(u, 6)?.replace('<', "\u{2039}"))
}

fn chunks(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<String>> {
    let len = u.int_in_range(0..=MAX_CHUNKS)?;
    (0..len).map(|_| text(u)).collect()
}

/// A tool call the provider got wrong in a way that fails the whole batch.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum Defect {
    NoId,
    NoName,
    NonObjectArguments(Json),
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Call {
    tool: u8,
    args: Args,
    /// Byte offsets where the argument JSON is split into deltas.
    splits: Vec<u8>,
    defect: Option<Defect>,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum End {
    /// The reply finishes on its own (on tool calls when it has any).
    Natural,
    /// The reply stops at the output token limit.
    OutputLimit,
    /// The stream breaks off before the event that ends the reply.
    Truncated(u16),
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Response {
    #[arbitrary(with = chunks)]
    reasoning: Vec<String>,
    #[arbitrary(with = text)]
    signature: String,
    #[arbitrary(with = chunks)]
    text: Vec<String>,
    calls: Vec<Call>,
    input_tokens: u16,
    cached_tokens: u16,
    output_tokens: u16,
    end: End,
}

/// How events are framed. Each event takes the next style, cycling.
#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Framing {
    styles: Vec<u8>,
    done: bool,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum Markup {
    Tag(u8),
    Text(#[arbitrary(with = text)] String),
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    response: Response,
    framing: Framing,
    /// Chunk sizes the encoded streams are delivered in.
    splits: Vec<u8>,
    raw: Vec<u8>,
    markup: Vec<Markup>,
}

pub fn run(input: Input) {
    let Input {
        response,
        framing,
        splits,
        raw,
        markup,
    } = input;
    let mut outcomes = Vec::new();
    for wire in WIRES {
        let bytes = encode(wire, &response, &framing);
        let (result, events) = parse_split(wire, &bytes, &splits);
        let expected = expected(wire, &response);
        match (&result, &expected) {
            (Ok(parsed), Ok(expected)) => {
                assert_eq!(parsed, expected, "{wire:?} parsed the stream differently");
                check_drafts(wire, parsed, &events);
            }
            (Err(error), Err(kind)) => assert!(
                kind.matches(error),
                "{wire:?} failed with {error:?}, expected {kind:?}"
            ),
            _ => panic!("{wire:?}: got {result:?}, expected {expected:?}"),
        }
        outcomes.push((
            wire,
            result.map(Semantics::of).map_err(|e| ErrorKind::of(&e)),
        ));
    }
    let (first_wire, first) = &outcomes[0];
    for (wire, outcome) in &outcomes[1..] {
        assert_eq!(outcome, first, "{wire:?} and {first_wire:?} disagree");
    }

    for wire in WIRES {
        let _ = parse_split(wire, &raw, &splits);
    }
    if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
        for wire in WIRES {
            let _ = wire.parse_response(&value);
        }
    }
    check_markup_fallback(&markup);
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

fn call_id(index: usize) -> String {
    format!("call_{index}")
}

fn call_name(call: &Call) -> &'static str {
    TOOL_NAMES[usize::from(call.tool) % TOOL_NAMES.len()]
}

fn arguments(call: &Call) -> String {
    match &call.defect {
        Some(Defect::NonObjectArguments(json)) => match json.to_value(2) {
            value @ Value::Object(_) => Value::Array(vec![value]).to_string(),
            value => value.to_string(),
        },
        _ => call.args.encode(),
    }
}

/// `args` split at the call's offsets, snapped to character boundaries.
fn argument_chunks(call: &Call) -> Vec<String> {
    let args = arguments(call);
    let mut cuts: Vec<usize> = call
        .splits
        .iter()
        .take(4)
        .map(|cut| smelt_text::snap(&args, usize::from(*cut) % (args.len() + 1)))
        .collect();
    cuts.sort_unstable();
    let mut pieces = Vec::new();
    let mut start = 0;
    for cut in cuts.into_iter().chain([args.len()]) {
        if cut > start {
            pieces.push(args[start..cut].to_string());
            start = cut;
        }
    }
    pieces
}

fn calls(response: &Response) -> impl Iterator<Item = (usize, &Call)> {
    response.calls.iter().take(MAX_CALLS).enumerate()
}

/// Logical events of one wire, and the index of the one that ends the reply.
fn events(wire: WireApi, response: &Response) -> (Vec<Value>, usize) {
    let has_calls = calls(response).next().is_some();
    let natural = matches!(response.end, End::Natural | End::Truncated(_));
    let mut events = Vec::new();
    let terminal;
    match wire {
        WireApi::AnthropicMessages => {
            events.push(json!({"type": "message_start", "message": {"usage": {
                "input_tokens": response.input_tokens,
                "cache_read_input_tokens": response.cached_tokens,
                "output_tokens": 1,
            }}}));
            let mut index = 0;
            if !response.reasoning.is_empty() {
                events.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "thinking", "thinking": ""}}));
                for chunk in &response.reasoning {
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "thinking_delta", "thinking": chunk}}));
                }
                events.push(json!({"type": "content_block_delta", "index": index,
                    "delta": {"type": "signature_delta", "signature": response.signature}}));
                events.push(json!({"type": "content_block_stop", "index": index}));
                index += 1;
            }
            if !response.text.is_empty() {
                events.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "text", "text": ""}}));
                for chunk in &response.text {
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "text_delta", "text": chunk}}));
                }
                events.push(json!({"type": "content_block_stop", "index": index}));
                index += 1;
            }
            for (call_index, call) in calls(response) {
                let mut block = json!({"type": "tool_use", "input": {}});
                if !matches!(call.defect, Some(Defect::NoId)) {
                    block["id"] = json!(call_id(call_index));
                }
                if !matches!(call.defect, Some(Defect::NoName)) {
                    block["name"] = json!(call_name(call));
                }
                events.push(
                    json!({"type": "content_block_start", "index": index, "content_block": block}),
                );
                for chunk in argument_chunks(call) {
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "input_json_delta", "partial_json": chunk}}));
                }
                events.push(json!({"type": "content_block_stop", "index": index}));
                index += 1;
            }
            let stop = match (natural, has_calls) {
                (false, _) => "max_tokens",
                (true, true) => "tool_use",
                (true, false) => "end_turn",
            };
            events.push(
                json!({"type": "message_delta", "delta": {"stop_reason": stop},
                "usage": {"output_tokens": response.output_tokens}}),
            );
            terminal = events.len();
            events.push(json!({"type": "message_stop"}));
        }
        WireApi::OpenAiResponses => {
            if !response.reasoning.is_empty() {
                events.push(json!({"type": "response.output_item.added",
                    "item": {"type": "reasoning", "id": "rs_1"}}));
                events.push(json!({"type": "response.reasoning_summary_part.added",
                    "item_id": "rs_1", "summary_index": 0}));
                for chunk in &response.reasoning {
                    events.push(json!({"type": "response.reasoning_summary_text.delta",
                        "item_id": "rs_1", "summary_index": 0, "delta": chunk}));
                }
                events.push(json!({"type": "response.reasoning_summary_text.done",
                    "item_id": "rs_1", "summary_index": 0, "text": response.reasoning.concat()}));
                events.push(json!({"type": "response.output_item.done",
                    "item": responses_reasoning_item(response, true)}));
            }
            for chunk in &response.text {
                events.push(json!({"type": "response.output_text.delta", "delta": chunk}));
            }
            for (call_index, call) in calls(response) {
                let item_id = format!("fc_{call_index}");
                let mut item = json!({"type": "function_call"});
                if !matches!(call.defect, Some(Defect::NoId)) {
                    item["id"] = json!(item_id);
                    item["call_id"] = json!(call_id(call_index));
                }
                if !matches!(call.defect, Some(Defect::NoName)) {
                    item["name"] = json!(call_name(call));
                }
                events.push(json!({"type": "response.output_item.added", "item": item}));
                for chunk in argument_chunks(call) {
                    events.push(json!({"type": "response.function_call_arguments.delta",
                        "item_id": item_id, "delta": chunk}));
                }
                events.push(json!({"type": "response.function_call_arguments.done",
                    "item_id": item_id, "arguments": arguments(call)}));
                let mut done = item;
                done["arguments"] = json!(arguments(call));
                events.push(json!({"type": "response.output_item.done", "item": done}));
            }
            let usage = json!({
                "input_tokens": u32::from(response.input_tokens) + u32::from(response.cached_tokens),
                "input_tokens_details": {"cached_tokens": response.cached_tokens},
                "output_tokens": response.output_tokens,
            });
            terminal = events.len();
            events.push(if natural {
                json!({"type": "response.completed", "response": {"usage": usage}})
            } else {
                json!({"type": "response.incomplete", "response": {"usage": usage,
                    "incomplete_details": {"reason": "max_output_tokens"}}})
            });
        }
        WireApi::ChatCompletions => {
            for chunk in &response.reasoning {
                events.push(
                    json!({"choices": [{"index": 0, "delta": {"reasoning_content": chunk}}]}),
                );
            }
            for chunk in &response.text {
                events.push(json!({"choices": [{"index": 0, "delta": {"content": chunk}}]}));
            }
            for (call_index, call) in calls(response) {
                let mut first = json!({"index": call_index, "type": "function", "function": {}});
                if !matches!(call.defect, Some(Defect::NoId)) {
                    first["id"] = json!(call_id(call_index));
                }
                if !matches!(call.defect, Some(Defect::NoName)) {
                    first["function"]["name"] = json!(call_name(call));
                }
                events.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [first]}}]}));
                for chunk in argument_chunks(call) {
                    events.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": call_index, "function": {"arguments": chunk}}]}}]}));
                }
            }
            let finish = match (natural, has_calls) {
                (false, _) => "length",
                (true, true) => "tool_calls",
                (true, false) => "stop",
            };
            terminal = events.len();
            events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}));
            events.push(json!({"choices": [], "usage": {
                "prompt_tokens": u32::from(response.input_tokens) + u32::from(response.cached_tokens),
                "prompt_tokens_details": {"cached_tokens": response.cached_tokens},
                "completion_tokens": response.output_tokens,
            }}));
        }
    }
    (events, terminal)
}

fn responses_reasoning_item(response: &Response, with_id: bool) -> Value {
    let mut item = json!({
        "type": "reasoning",
        "summary": [{"type": "summary_text", "text": response.reasoning.concat()}],
        "encrypted_content": response.signature,
    });
    if with_id {
        item["id"] = json!("rs_1");
    }
    item
}

/// The wire bytes of `response`: each event framed by the next style.
fn encode(wire: WireApi, response: &Response, framing: &Framing) -> Vec<u8> {
    let (events, terminal) = events(wire, response);
    let mut out = Vec::new();
    let mut terminal_end = 0;
    for (index, event) in events.iter().enumerate() {
        let style = framing
            .styles
            .get(index % framing.styles.len().max(1))
            .copied()
            .unwrap_or(0);
        frame(&mut out, event, style);
        if index == terminal {
            terminal_end = out.len();
        }
    }
    if framing.done {
        out.extend_from_slice(b"data: [DONE]\n\n");
    }
    if let End::Truncated(at) = response.end {
        out.truncate(usize::from(at) % terminal_end);
    }
    out
}

/// Append one SSE frame for `event`. Style bits: CRLF line ends, an
/// `event:` line, multi-line data, no space after `data:`, a comment line,
/// a keepalive frame before, and an `id:` line.
fn frame(out: &mut Vec<u8>, event: &Value, style: u8) {
    let newline: &[u8] = if style & 1 != 0 { b"\r\n" } else { b"\n" };
    let line = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(newline);
    };
    if style & 32 != 0 {
        line(out, "data:");
        line(out, "");
    }
    if style & 16 != 0 {
        line(out, ": keepalive");
    }
    if style & 64 != 0 {
        line(out, "id: 7");
    }
    if style & 2 != 0 {
        line(
            out,
            &format!("event: {}", event["type"].as_str().unwrap_or("message")),
        );
    }
    let prefix = if style & 8 != 0 { "data:" } else { "data: " };
    if style & 4 != 0 {
        let pretty = serde_json::to_string_pretty(event).expect("JSON value serializes");
        for data in pretty.lines() {
            line(out, &format!("{prefix}{data}"));
        }
    } else {
        line(out, &format!("{prefix}{event}"));
    }
    line(out, "");
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse `bytes` delivered whole and delivered in `splits`-sized chunks;
/// both must give the same response and the same drafts.
fn parse_split(
    wire: WireApi,
    bytes: &[u8],
    splits: &[u8],
) -> (Result<ParsedResponse, ProviderError>, Vec<Draft>) {
    let whole = parse_chunks(wire, [bytes]);
    let mut chunks = Vec::new();
    let mut offset = 0;
    for split in splits.iter().take(64) {
        let end = (offset + usize::from(*split)).min(bytes.len());
        chunks.push(&bytes[offset..end]);
        offset = end;
    }
    chunks.push(&bytes[offset..]);
    let split = parse_chunks(wire, chunks);
    assert_eq!(
        format!("{:?}", split.0),
        format!("{:?}", whole.0),
        "{wire:?} result depends on chunk boundaries"
    );
    assert_eq!(
        split.1, whole.1,
        "{wire:?} drafts depend on chunk boundaries"
    );
    whole
}

fn parse_chunks<'a>(
    wire: WireApi,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> (Result<ParsedResponse, ProviderError>, Vec<Draft>) {
    let cancel = CancellationToken::new();
    let mut parser = StreamParser::new(wire, 1_700_000_000);
    let mut events = Vec::new();
    let mut on_event = |event: ProviderStreamEvent<'_>| events.push(Draft::of(event));
    for chunk in chunks {
        if let Err(error) = parser.feed(chunk, &cancel, &mut on_event) {
            let again = parser.feed(b"data: {}\n\n", &cancel, &mut |_| {
                panic!("{wire:?} dispatched an event after failing")
            });
            assert_eq!(
                format!("{:?}", again.err()),
                format!("{:?}", Some(&error)),
                "{wire:?} failure is not terminal"
            );
            return (Err(error), events);
        }
    }
    let result = parser
        .finish()
        .and_then(|parsed| parsed.validate().map(|()| parsed));
    (result, events)
}

// ---------------------------------------------------------------------------
// Expectations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorKind {
    /// The stream ended without the event that completes the reply.
    Incomplete,
    /// The reply completed with a tool-call batch that must not run.
    Malformed,
}

impl ErrorKind {
    fn of(error: &ProviderError) -> Self {
        match error {
            ProviderError::MalformedResponse { .. } => Self::Malformed,
            _ => Self::Incomplete,
        }
    }

    fn matches(self, error: &ProviderError) -> bool {
        Self::of(error) == self
    }
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn expected(wire: WireApi, response: &Response) -> Result<ParsedResponse, ErrorKind> {
    if matches!(response.end, End::Truncated(_)) {
        return Err(ErrorKind::Incomplete);
    }
    let valid_calls = calls(response).all(|(_, call)| {
        call.defect.is_none()
            && matches!(
                serde_json::from_str::<Value>(&arguments(call)),
                Ok(Value::Object(_))
            )
    });
    if !valid_calls {
        return Err(ErrorKind::Malformed);
    }
    let natural = matches!(response.end, End::Natural);
    let has_calls = calls(response).next().is_some();
    let reasoning = non_empty(response.reasoning.concat());
    let thought = !response.reasoning.is_empty();
    let (ending, finish_reason, reasoning_parts, reasoning_blocks) = match wire {
        WireApi::AnthropicMessages => (
            match (natural, has_calls) {
                (false, _) => Ending::OutputLimit,
                (true, true) => Ending::ToolCalls,
                (true, false) => Ending::Complete,
            },
            Some(match (natural, has_calls) {
                (false, _) => "max_tokens",
                (true, true) => "tool_use",
                (true, false) => "end_turn",
            }),
            Vec::new(),
            thought.then(|| {
                let mut data = json!({"type": "thinking", "thinking": response.reasoning.concat()});
                if !response.signature.is_empty() {
                    data["signature"] = json!(response.signature);
                }
                vec![ReasoningBlock {
                    provider: ReasoningBlock::ANTHROPIC.into(),
                    data,
                }]
            }),
        ),
        WireApi::OpenAiResponses => (
            if natural {
                Ending::Complete
            } else {
                Ending::OutputLimit
            },
            (!natural).then_some("max_output_tokens"),
            Vec::new(),
            thought.then(|| {
                vec![ReasoningBlock {
                    provider: ReasoningBlock::OPENAI_RESPONSES.into(),
                    data: responses_reasoning_item(response, false),
                }]
            }),
        ),
        WireApi::ChatCompletions => (
            match (natural, has_calls) {
                (false, _) => Ending::OutputLimit,
                (true, true) => Ending::ToolCalls,
                (true, false) => Ending::Complete,
            },
            Some(match (natural, has_calls) {
                (false, _) => "length",
                (true, true) => "tool_calls",
                (true, false) => "stop",
            }),
            reasoning
                .iter()
                .map(|content| CompletedReasoningPart {
                    kind: ReasoningKind::Raw,
                    content: content.clone(),
                })
                .collect(),
            thought.then(|| {
                vec![ReasoningBlock {
                    provider: ReasoningBlock::CHAT_COMPLETIONS.into(),
                    data: json!({"field": "reasoning_content"}),
                }]
            }),
        ),
    };
    let input = u32::from(response.input_tokens);
    let cached = u32::from(response.cached_tokens);
    let output = u32::from(response.output_tokens);
    Ok(ParsedResponse {
        ending,
        finish_reason: finish_reason.map(str::to_owned),
        stop_reason: None,
        system_fingerprint: None,
        content: non_empty(response.text.concat()),
        reasoning,
        reasoning_parts,
        reasoning_blocks,
        tool_calls: calls(response)
            .map(|(index, call)| {
                protocol::ToolCall::new(
                    call_id(index),
                    protocol::FunctionCall {
                        name: call_name(call).into(),
                        arguments: arguments(call),
                    },
                )
            })
            .collect(),
        usage: TokenUsage {
            prompt_tokens: Some(input),
            completion_tokens: Some(output),
            cache_read_tokens: Some(cached),
            cache_write_tokens: None,
            reasoning_tokens: None,
            context_tokens: Some(input + cached + output),
        },
    })
}

/// What every wire reports the same way.
#[derive(Debug, PartialEq)]
struct Semantics {
    content: Option<String>,
    reasoning: Option<String>,
    tool_calls: Vec<protocol::ToolCall>,
    usage: TokenUsage,
    limited: bool,
}

impl Semantics {
    fn of(parsed: ParsedResponse) -> Self {
        Self {
            limited: parsed.ending == Ending::OutputLimit,
            content: parsed.content,
            reasoning: parsed.reasoning,
            tool_calls: parsed.tool_calls,
            usage: parsed.usage,
        }
    }
}

/// One streamed draft event, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Draft {
    Text(String),
    Reasoning(String),
    ToolStarted {
        stream: String,
        call_id: Option<String>,
    },
    ToolArgs {
        stream: String,
        delta: String,
    },
    ToolFinished {
        call_id: String,
        name: String,
        arguments: String,
    },
    Other(String),
}

impl Draft {
    fn of(event: ProviderStreamEvent<'_>) -> Self {
        match event {
            ProviderStreamEvent::TextDelta(text) => Draft::Text(text.into()),
            ProviderStreamEvent::Reasoning(ReasoningStreamEvent::Delta { delta, .. }) => {
                Draft::Reasoning(delta.into())
            }
            ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Started {
                stream_id,
                call_id,
                ..
            }) => Draft::ToolStarted {
                stream: stream_id.into(),
                call_id: call_id.map(str::to_owned),
            },
            ProviderStreamEvent::ToolCall(ToolCallStreamEvent::ArgsDelta {
                stream_id,
                delta,
                ..
            }) => Draft::ToolArgs {
                stream: stream_id.into(),
                delta: delta.into(),
            },
            ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Finished {
                call_id,
                tool_name,
                arguments,
                ..
            }) => Draft::ToolFinished {
                call_id: call_id.into(),
                name: tool_name.into(),
                arguments: arguments.into(),
            },
            other => Draft::Other(format!("{other:?}")),
        }
    }
}

/// The drafts streamed while parsing add up to the parsed response.
fn check_drafts(wire: WireApi, parsed: &ParsedResponse, drafts: &[Draft]) {
    let text: String = drafts
        .iter()
        .filter_map(|d| match d {
            Draft::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        Some(text).filter(|t| !t.is_empty()),
        parsed.content,
        "{wire:?} text drafts"
    );
    let reasoning: String = drafts
        .iter()
        .filter_map(|d| match d {
            Draft::Reasoning(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        Some(reasoning).filter(|t| !t.is_empty()),
        parsed.reasoning,
        "{wire:?} reasoning drafts"
    );
    for call in &parsed.tool_calls {
        let streams: Vec<&String> = drafts
            .iter()
            .filter_map(|d| match d {
                Draft::ToolStarted { stream, call_id } if call_id.as_ref() == Some(&call.id) => {
                    Some(stream)
                }
                _ => None,
            })
            .collect();
        let stream = streams.first().copied().expect("tool call draft started");
        let streamed: String = drafts
            .iter()
            .filter_map(|d| match d {
                Draft::ToolArgs { stream: s, delta } if s == stream => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            streamed, call.function.arguments,
            "{wire:?} argument drafts"
        );
        assert!(
            drafts.contains(&Draft::ToolFinished {
                call_id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            }),
            "{wire:?} never finished the draft of {}",
            call.id
        );
    }
}

/// Tool calls taken from answer markup leave no markup behind.
fn check_markup_fallback(markup: &[Markup]) {
    let content: String = markup
        .iter()
        .take(16)
        .map(|piece| match piece {
            Markup::Tag(index) => MARKUP[usize::from(*index) % MARKUP.len()].to_string(),
            Markup::Text(text) => text.clone(),
        })
        .collect();
    let reply = |content: &str| {
        WireApi::ChatCompletions
            .parse_response(
                &json!({"choices": [{"message": {"content": content}, "finish_reason": "stop"}]}),
            )
            .expect("a reply with content parses")
    };
    let parsed = reply(&content);
    if parsed.tool_calls.is_empty() {
        assert_eq!(
            parsed.content.as_deref(),
            Some(content.as_str()),
            "content changed"
        );
        return;
    }
    let Some(cleaned) = parsed.content else {
        return;
    };
    let again = reply(&cleaned);
    assert!(
        again.tool_calls.is_empty(),
        "cleaned content still has tool calls"
    );
    assert_eq!(again.content.as_deref(), Some(cleaned.as_str()));
}
