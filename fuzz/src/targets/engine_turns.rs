//! Deterministic simulation of the real engine task.
//!
//! A scripted provider answers chat requests in-process, a scripted frontend
//! answers tool evaluation, permission and dispatch requests, and tokio runs
//! with paused virtual time on a single thread. Nothing touches the network,
//! so equal inputs produce equal event traces. Oracles check the event
//! grammar, canonical history deltas, the wire messages sent to the provider,
//! and that a settled engine never leaves a turn open.

use crate::history::Json;
use arbitrary::Arbitrary;
use bytes::Bytes;
use engine::{EngineConfig, EngineHandle};
use protocol::clock::VirtualClock;
use protocol::{
    AgentMode, Audience, Content, Decision, EngineEvent, HistoryItem, InvocationId, ModelConfig,
    ModelHistorySource, ModelTarget, ReasoningEffort, RequestRuntimeConfig, StartTurnInput,
    StartTurnPayload, SteerId, ToolDef, ToolEvaluation, ToolExecutionMode, ToolMetadata,
    TurnHistory, UiCommand,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smelt_llm::ChatTransport;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const MAX_REPLIES: usize = 8;
const MAX_OPS: usize = 48;
const MAX_CALLS_PER_REPLY: usize = 3;
const MAX_PROVIDER_REQUESTS: usize = 80;
const QUIESCENCE_IDLE_YIELDS: u32 = 48;
const QUIESCENCE_ROUND_LIMIT: u32 = 20_000;
const SETTLE_ROUNDS: u32 = 60;
const SETTLE_STEP: Duration = Duration::from_secs(30);
const TOOL_NAMES: [&str; 4] = [
    "sim_concurrent",
    "sim_sequential",
    "sim_hooked",
    "sim_unknown",
];

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
pub struct Input {
    policy: Policy,
    replies: Vec<Reply>,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
struct Policy {
    evaluation: EvaluationPolicy,
    permission: PermissionPolicy,
    dispatch: DispatchPolicy,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum EvaluationPolicy {
    Allow,
    Ask,
    Deny,
    Error,
    Hold,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum PermissionPolicy {
    Approve,
    Reject,
    Hold,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum DispatchPolicy {
    Succeed,
    Fail,
    Hold,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct Reply {
    body: ReplyBody,
    gated: bool,
    /// Words of signed thinking before the answer.
    thinking: Option<u8>,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum ReplyBody {
    Text {
        words: u8,
    },
    /// Tool calls, after a few words of text when `words` is set.
    Tools {
        words: Option<u8>,
        calls: Vec<ToolCallSpec>,
    },
    Http {
        status: HttpFailure,
    },
    Truncated {
        after_events: u8,
    },
    Garbage,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
struct ToolCallSpec {
    tool: u8,
    id_reuse: bool,
    args: Vec<(u8, Json)>,
}

impl ToolCallSpec {
    fn arguments(&self) -> String {
        let args: serde_json::Map<String, Value> = self
            .args
            .iter()
            .take(4)
            .map(|(key, value)| (format!("k{key}"), value.to_value(2)))
            .collect();
        Value::Object(args).to_string()
    }
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum HttpFailure {
    BadRequest,
    Unauthorized,
    ContextWindow,
    RateLimited,
    ServerError,
    Overloaded,
}

#[derive(Arbitrary, Debug, Clone, Serialize, Deserialize)]
enum Op {
    Start { words: u8 },
    Steer { words: u8 },
    Unsteer,
    Cancel,
    Pump { chunks: u8 },
    Resolve { slot: u8, outcome: u8 },
    Advance { millis: u16 },
    SetMode { mode: u8 },
    Settle,
}

/// Run one scenario against the real engine task and check every oracle.
pub fn run(input: Input) {
    simulate(input, false, drop);
}

/// Run a scenario and return the serialized event trace, for determinism checks.
pub fn trace(input: Input) -> Vec<String> {
    simulate(input, true, |sim| sim.trace)
}

fn simulate<T>(input: Input, record_trace: bool, finish: impl FnOnce(Sim) -> T) -> T {
    crate::runtime::with_engine_runtime(async move |_| {
        let mut sim = Sim::new(input);
        sim.record_trace |= record_trace;
        sim.run().await;
        finish(sim)
    })
}

// ---------------------------------------------------------------------------
// Scripted provider
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Wire {
    replies: VecDeque<Reply>,
    requests: usize,
    bodies: Vec<Value>,
    tool_use_counter: usize,
    gates: VecDeque<Gate>,
}

struct Gate {
    tx: tokio::sync::mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    chunks: VecDeque<Bytes>,
}

struct ScriptedTransport {
    wire: Arc<Mutex<Wire>>,
}

impl ChatTransport for ScriptedTransport {
    fn send(
        &self,
        request: reqwest::Request,
    ) -> Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>> {
        let wire = Arc::clone(&self.wire);
        let body: Value = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(|bytes| serde_json::from_slice(bytes).expect("provider request body is JSON"))
            .unwrap_or(Value::Null);
        Box::pin(async move { Ok(wire.lock().unwrap().respond(&body)) })
    }
}

impl Wire {
    fn respond(&mut self, body: &Value) -> reqwest::Response {
        self.requests += 1;
        assert!(
            self.requests <= MAX_PROVIDER_REQUESTS,
            "engine issued more than {MAX_PROVIDER_REQUESTS} provider requests for one scenario"
        );
        check_anthropic_wire(body);
        if let Some(previous) = self.bodies.last() {
            check_cached_prefix(previous, body);
        }
        self.bodies.push(body.clone());

        let reply = self.replies.pop_front().unwrap_or(Reply {
            body: ReplyBody::Text { words: 1 },
            gated: false,
            thinking: None,
        });
        let (status, chunks) = self.render(&reply);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut gate = Gate {
            tx,
            chunks: chunks.into(),
        };
        if reply.gated && status == 200 {
            self.gates.push_back(gate);
        } else {
            while let Some(chunk) = gate.chunks.pop_front() {
                let _ = gate.tx.send(Ok(chunk));
            }
        }
        let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
        let response = http::Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .expect("build scripted response");
        reqwest::Response::from(response)
    }

    fn render(&mut self, reply: &Reply) -> (u16, Vec<Bytes>) {
        let thinking = reply.thinking.map(words_text);
        match &reply.body {
            ReplyBody::Text { words } => (
                200,
                sse(reply_events(
                    thinking.as_deref(),
                    Some(&words_text(*words)),
                    &[],
                )),
            ),
            ReplyBody::Tools { words, calls } => {
                let calls: Vec<(String, String, String)> = calls
                    .iter()
                    .take(MAX_CALLS_PER_REPLY)
                    .map(|spec| {
                        let name = TOOL_NAMES[usize::from(spec.tool) % TOOL_NAMES.len()];
                        let id = if spec.id_reuse {
                            "reused".to_owned()
                        } else {
                            self.tool_use_counter += 1;
                            format!("call-{}", self.tool_use_counter)
                        };
                        (name.to_owned(), id, spec.arguments())
                    })
                    .collect();
                let text = words.map(words_text);
                (
                    200,
                    sse(reply_events(thinking.as_deref(), text.as_deref(), &calls)),
                )
            }
            ReplyBody::Http { status } => {
                let (code, message) = match status {
                    HttpFailure::BadRequest => (400, "bad request"),
                    HttpFailure::Unauthorized => (401, "invalid api key"),
                    HttpFailure::ContextWindow => {
                        (400, "prompt is too long: maximum context length")
                    }
                    HttpFailure::RateLimited => (429, "rate limited"),
                    HttpFailure::ServerError => (500, "internal error"),
                    HttpFailure::Overloaded => (529, "overloaded"),
                };
                let error =
                    json!({"type": "error", "error": {"type": "api_error", "message": message}});
                (code, vec![Bytes::from(error.to_string())])
            }
            ReplyBody::Truncated { after_events } => {
                let mut events = reply_events(thinking.as_deref(), Some("cut off mid stream"), &[]);
                events.truncate(usize::from(*after_events) % events.len());
                (200, sse(events))
            }
            ReplyBody::Garbage => (200, vec![Bytes::from_static(b"data: {not json\n\n")]),
        }
    }

    /// Release up to `chunks` gated chunks, oldest response first, closing
    /// each stream once its last chunk is delivered.
    fn pump(&mut self, mut chunks: usize) {
        while chunks > 0 {
            let Some(gate) = self.gates.front_mut() else {
                return;
            };
            match gate.chunks.pop_front() {
                Some(chunk) => {
                    let _ = gate.tx.send(Ok(chunk));
                    chunks -= 1;
                }
                None => {
                    self.gates.pop_front();
                }
            }
            if self
                .gates
                .front()
                .is_some_and(|gate| gate.chunks.is_empty())
            {
                self.gates.pop_front();
            }
        }
    }

    fn pump_all(&mut self) {
        self.pump(usize::MAX / 2);
    }
}

fn words_text(words: u8) -> String {
    (0..=usize::from(words % 6))
        .map(|index| format!("word{index}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sse(events: Vec<Value>) -> Vec<Bytes> {
    events
        .into_iter()
        .map(|event| Bytes::from(format!("data: {event}\n\n")))
        .collect()
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {
        "id": "msg", "type": "message", "role": "assistant", "content": [], "model": "sim",
        "stop_reason": null, "usage": {"input_tokens": 5, "output_tokens": 1}}})
}

/// An Anthropic reply: optional signed thinking, optional text, then tool calls.
fn reply_events(
    thinking: Option<&str>,
    text: Option<&str>,
    calls: &[(String, String, String)],
) -> Vec<Value> {
    let mut events = vec![message_start()];
    let mut index = 0;
    if let Some(thinking) = thinking {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": ""}}));
        events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": thinking}}));
        events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": format!("sig-{index}")}}));
        events.push(json!({"type": "content_block_stop", "index": index}));
        index += 1;
    }
    if let Some(text) = text {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}));
        events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}));
        events.push(json!({"type": "content_block_stop", "index": index}));
        index += 1;
    }
    for (name, id, arguments) in calls {
        events.push(json!({"type": "content_block_start", "index": index,
            "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}));
        events.push(json!({"type": "content_block_delta", "index": index,
            "delta": {"type": "input_json_delta", "partial_json": arguments}}));
        events.push(json!({"type": "content_block_stop", "index": index}));
        index += 1;
    }
    let stop = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 12}}));
    events.push(json!({"type": "message_stop"}));
    events
}

/// Consecutive requests of a session share their cached prefix: the same
/// system prompt and tools, and the earlier request's messages first. The
/// moving `cache_control` marker is ignored.
fn check_cached_prefix(previous: &Value, body: &Value) {
    let previous = strip_cache_markers(previous);
    let body = strip_cache_markers(body);
    for field in ["system", "tools"] {
        assert_eq!(
            previous.get(field),
            body.get(field),
            "cached `{field}` changed between requests"
        );
    }
    let empty = Vec::new();
    let earlier = previous["messages"].as_array().unwrap_or(&empty);
    let later = body["messages"].as_array().unwrap_or(&empty);
    let shared = earlier
        .iter()
        .zip(later)
        .take_while(|(a, b)| a == b)
        .count();
    assert!(
        shared == earlier.len(),
        "request drops cached message {shared}:\n  before: {}\n   after: {}",
        earlier.get(shared).unwrap_or(&Value::Null),
        later.get(shared).unwrap_or(&Value::Null)
    );
}

fn strip_cache_markers(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| *key != "cache_control")
                .map(|(key, value)| (key.clone(), strip_cache_markers(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(strip_cache_markers).collect()),
        other => other.clone(),
    }
}

/// Every `tool_use` in an assistant message must be answered by `tool_result`
/// blocks in the very next user message, and no result may be unmatched.
fn check_anthropic_wire(body: &Value) {
    let Some(messages) = body["messages"].as_array() else {
        return;
    };
    let blocks = |message: &Value, kind: &str, key: &str| -> Vec<String> {
        message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == kind)
            .filter_map(|block| block[key].as_str().map(str::to_owned))
            .collect()
    };
    for (index, message) in messages.iter().enumerate() {
        let uses = blocks(message, "tool_use", "id");
        let results = blocks(message, "tool_result", "tool_use_id");
        if message["role"] == "assistant" && !uses.is_empty() {
            // Consecutive user messages are one turn on the wire.
            let mut got: Vec<String> = messages[index + 1..]
                .iter()
                .take_while(|next| next["role"] == "user")
                .flat_map(|next| blocks(next, "tool_result", "tool_use_id"))
                .collect();
            let mut expected = uses.clone();
            expected.sort();
            got.sort();
            assert_eq!(
                expected, got,
                "assistant tool_use blocks are not answered by the following user turn: {body}"
            );
        }
        if !results.is_empty() {
            let assistant = messages[..index]
                .iter()
                .rev()
                .find(|earlier| earlier["role"] == "assistant")
                .map(|earlier| blocks(earlier, "tool_use", "id"))
                .unwrap_or_default();
            for id in &results {
                assert!(
                    assistant.contains(id),
                    "tool_result {id} has no tool_use in the preceding assistant message: {body}"
                );
            }
        }
    }
    if let Some(last) = messages.last() {
        assert_eq!(
            last["role"], "user",
            "request must end with a user message: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// Simulation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolPhase {
    Started,
    Settled,
}

enum Pending {
    Evaluation {
        request_id: u64,
        invocation_id: InvocationId,
    },
    Permission {
        request_id: u64,
        invocation_id: InvocationId,
    },
    Dispatch {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
    },
}

/// What the frontend last said about a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Allowed,
    /// The call needs the user's permission.
    Asked,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SteerAnswer {
    Steered,
    Withdrawn,
}

struct Sim {
    policy: Policy,
    ops: Vec<Op>,
    handle: EngineHandle,
    wire: Arc<Mutex<Wire>>,
    clock: Arc<VirtualClock>,
    pending: Vec<Pending>,
    history: Vec<HistoryItem>,
    /// Each tool invocation's phase, in the order they started.
    tools: Vec<(InvocationId, ToolPhase)>,
    verdicts: HashMap<InvocationId, Verdict>,
    active_turn: Option<u64>,
    next_turn: u64,
    /// Every steer sent, with the marker its text starts with.
    steers: Vec<(SteerId, String)>,
    /// The engine's answer to each steer: committed or withdrawn, once.
    answers: HashMap<SteerId, SteerAnswer>,
    /// The steers of the active turn, which a withdrawal targets.
    turn_steers: Vec<SteerId>,
    turn_markers: Vec<String>,
    mode: AgentMode,
    record_trace: bool,
    trace: Vec<String>,
    /// Request and invocation ids are unique per process, so the trace
    /// names each by the order it first appeared in.
    trace_ids: crate::trace::TraceIds,
}

impl Sim {
    fn new(input: Input) -> Self {
        let wire = Arc::new(Mutex::new(Wire {
            replies: input.replies.into_iter().take(MAX_REPLIES).collect(),
            ..Wire::default()
        }));
        let clock = Arc::new(VirtualClock::new(
            Instant::now(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        ));
        let config = EngineConfig {
            transport: Some(Arc::new(ScriptedTransport {
                wire: Arc::clone(&wire),
            })),
            ..EngineConfig::new(std::env::temp_dir(), clock.clone())
        };
        let handle = engine::start(config, Box::new(smelt_kernel::NoTools));
        Self {
            policy: input.policy,
            ops: input.ops.into_iter().take(MAX_OPS).collect(),
            handle,
            wire,
            clock,
            pending: Vec::new(),
            history: Vec::new(),
            tools: Vec::new(),
            verdicts: HashMap::new(),
            active_turn: None,
            next_turn: 1,
            steers: Vec::new(),
            answers: HashMap::new(),
            turn_steers: Vec::new(),
            turn_markers: Vec::new(),
            mode: AgentMode::read(),
            record_trace: std::env::var_os("SMELT_SIM_TRACE").is_some(),
            trace: Vec::new(),
            trace_ids: Default::default(),
        }
    }

    async fn run(&mut self) {
        self.quiesce().await;
        for op in std::mem::take(&mut self.ops) {
            self.apply(op).await;
            self.quiesce().await;
        }
        self.settle().await;
    }

    async fn apply(&mut self, op: Op) {
        match op {
            Op::Start { words } => {
                if self.active_turn.is_none() {
                    self.start_turn(words);
                }
            }
            Op::Steer { words } => {
                if self.active_turn.is_some() {
                    let id = SteerId::new(self.steers.len() as u64 + 1);
                    let marker = format!("steer-{}", self.steers.len());
                    self.handle.send(UiCommand::Steer {
                        id,
                        input: StartTurnInput::user(Content::text(format!(
                            "{marker} {}",
                            words_text(words)
                        ))),
                    });
                    self.steers.push((id, marker));
                    self.turn_steers.push(id);
                }
            }
            Op::Unsteer => {
                // The newest steer the engine has not answered yet.
                let unanswered = self
                    .turn_steers
                    .iter()
                    .rev()
                    .find(|id| !self.answers.contains_key(id))
                    .filter(|_| self.active_turn.is_some());
                if let Some(&id) = unanswered {
                    self.handle.send(UiCommand::Withdraw { ids: vec![id] });
                }
            }
            Op::Cancel => {
                self.handle.send(UiCommand::Cancel);
                self.quiesce().await;
                assert_eq!(
                    self.active_turn, None,
                    "a cancelled turn waits for something before it ends"
                );
            }
            Op::Pump { chunks } => self.wire.lock().unwrap().pump(usize::from(chunks) + 1),
            Op::Resolve { slot, outcome } => {
                if !self.pending.is_empty() {
                    let index = usize::from(slot) % self.pending.len();
                    let pending = self.pending.remove(index);
                    self.resolve(pending, outcome);
                }
            }
            Op::Advance { millis } => self.advance(Duration::from_millis(u64::from(millis))).await,
            Op::SetMode { mode } => {
                let modes = ["read", "plan", "write", "yolo"];
                self.mode =
                    AgentMode::parse(modes[usize::from(mode) % modes.len()]).expect("known mode");
                self.handle.send(UiCommand::SetMode {
                    mode: self.mode.clone(),
                });
            }
            Op::Settle => {}
        }
    }

    async fn advance(&mut self, by: Duration) {
        self.clock.advance(by);
        tokio::time::advance(by).await;
    }

    fn start_turn(&mut self, words: u8) {
        let turn_id = self.next_turn;
        self.next_turn += 1;
        self.active_turn = Some(turn_id);
        self.turn_steers.clear();
        let marker = format!("turn-{turn_id}");
        let text = format!("{marker} {}", words_text(words));
        self.turn_markers.push(marker);
        self.handle
            .send(UiCommand::StartTurn(Box::new(StartTurnPayload {
                turn_id,
                input: StartTurnInput::user(Content::text(text)),
                mode: self.mode.clone(),
                model_target: ModelTarget {
                    model: "sim-model".into(),
                    api_base: "http://scripted.invalid".into(),
                    api_key: "key".into(),
                    provider_type: "anthropic-compatible".into(),
                    provider: "sim".into(),
                    config: ModelConfig {
                        max_tokens: Some(4096),
                        context_window: Some(200_000),
                        supports_reasoning: Some(false),
                        ..ModelConfig::default()
                    },
                    agent: None,
                },
                request_config: RequestRuntimeConfig::default(),
                reasoning_effort: ReasoningEffort::Off,
                fast_mode: false,
                control_env: Default::default(),
                history: TurnHistory::Items(ModelHistorySource::items(self.history.clone())),
                session_id: "sim-session".into(),
                artifact_dir: std::env::temp_dir(),
                ephemeral: false,
                native_prompt: Default::default(),
                audience: Audience::INTERACTIVE,
                system_prompt: "simulated system prompt".into(),
                tools: sim_tools(),
            })));
    }

    /// Deliver engine events and answer scripted obligations until nothing
    /// changes for several consecutive scheduler turns.
    async fn quiesce(&mut self) {
        let mut idle = 0;
        for _ in 0..QUIESCENCE_ROUND_LIMIT {
            let mut progressed = false;
            while let Ok(event) = self.handle.try_recv() {
                self.absorb(event);
                progressed = true;
            }
            progressed |= self.apply_policies();
            tokio::task::yield_now().await;
            if progressed {
                idle = 0;
            } else {
                idle += 1;
                if idle >= QUIESCENCE_IDLE_YIELDS {
                    return;
                }
            }
        }
        panic!("engine event stream never quiesced");
    }

    /// Release everything that is held and let virtual time pass. A settled
    /// engine must have finished its turn.
    async fn settle(&mut self) {
        for _ in 0..SETTLE_ROUNDS {
            self.wire.lock().unwrap().pump_all();
            for pending in std::mem::take(&mut self.pending) {
                self.resolve(pending, 0);
            }
            self.advance(SETTLE_STEP).await;
            self.quiesce().await;
            if self.active_turn.is_none() && self.pending.is_empty() {
                break;
            }
        }
        assert!(
            self.active_turn.is_none(),
            "turn {:?} never finished after every pending request was answered",
            self.active_turn
        );
        let unsettled: Vec<InvocationId> = self
            .tools
            .iter()
            .filter(|(_, phase)| *phase != ToolPhase::Settled)
            .map(|(invocation, _)| *invocation)
            .collect();
        assert!(
            unsettled.is_empty(),
            "tool invocations {unsettled:?} never produced an outcome"
        );
        self.check_final_history();
    }

    /// Inputs reach the provider and the canonical history exactly once: every
    /// started turn is recorded once, a committed steer is recorded once, and
    /// a steer the engine did not commit never reaches history or the provider.
    fn check_final_history(&self) {
        let history = serde_json::to_string(&self.history).expect("serialize history");
        let occurrences = |marker: &str| history.matches(&format!("\"{marker} ")).count();
        let wire = self.wire.lock().unwrap();
        for marker in &self.turn_markers {
            assert_eq!(
                occurrences(marker),
                1,
                "turn input {marker} appears {} times in canonical history: {history}",
                occurrences(marker)
            );
        }
        for (id, marker) in &self.steers {
            let committed = self.answers.get(id) == Some(&SteerAnswer::Steered);
            let copies = occurrences(marker);
            let sent_to_provider = wire
                .bodies
                .iter()
                .any(|body| body.to_string().contains(&format!("{marker} ")));
            assert_eq!(
                copies,
                usize::from(committed),
                "steer {marker}: answer={:?}, history copies={copies}: {history}",
                self.answers.get(id)
            );
            assert!(
                committed || !sent_to_provider,
                "steer {marker} reached the provider but was never reported as steered"
            );
        }
    }

    /// Records the engine's answer to a steer, which it gives once.
    fn answer(&mut self, id: SteerId, answer: SteerAnswer) {
        if let Some(previous) = self.answers.insert(id, answer) {
            panic!("steer {id:?} was answered {answer:?} after {previous:?}");
        }
    }

    fn apply_policies(&mut self) -> bool {
        let mut progressed = false;
        let mut held = Vec::new();
        for pending in std::mem::take(&mut self.pending) {
            let policy_outcome = match &pending {
                Pending::Evaluation { .. } => match self.policy.evaluation {
                    EvaluationPolicy::Hold => None,
                    EvaluationPolicy::Allow => Some(0),
                    EvaluationPolicy::Ask => Some(1),
                    EvaluationPolicy::Deny => Some(2),
                    EvaluationPolicy::Error => Some(3),
                },
                Pending::Permission { .. } => match self.policy.permission {
                    PermissionPolicy::Hold => None,
                    PermissionPolicy::Approve => Some(0),
                    PermissionPolicy::Reject => Some(1),
                },
                Pending::Dispatch { .. } => match self.policy.dispatch {
                    DispatchPolicy::Hold => None,
                    DispatchPolicy::Succeed => Some(0),
                    DispatchPolicy::Fail => Some(1),
                },
            };
            match policy_outcome {
                Some(outcome) => {
                    self.resolve(pending, outcome);
                    progressed = true;
                }
                None => held.push(pending),
            }
        }
        self.pending = held;
        progressed
    }

    fn resolve(&mut self, pending: Pending, outcome: u8) {
        match pending {
            Pending::Evaluation {
                request_id,
                invocation_id,
            } => {
                let (decision, verdict) = match outcome % 4 {
                    0 => (Decision::Allow, Verdict::Allowed),
                    1 => (Decision::Ask, Verdict::Asked),
                    2 => (Decision::Deny, Verdict::Refused),
                    _ => (
                        Decision::Error("rejected by simulated preflight".into()),
                        Verdict::Refused,
                    ),
                };
                self.verdicts.insert(invocation_id, verdict);
                self.handle.send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision,
                        metadata: ToolMetadata::default(),
                    },
                });
            }
            Pending::Permission {
                request_id,
                invocation_id,
            } => {
                let approved = outcome.is_multiple_of(2);
                let verdict = if approved {
                    Verdict::Allowed
                } else {
                    Verdict::Refused
                };
                self.verdicts.insert(invocation_id, verdict);
                self.handle.send(UiCommand::PermissionDecision {
                    request_id,
                    approved,
                    message: None,
                });
            }
            Pending::Dispatch {
                request_id,
                invocation_id,
                call_id,
            } => {
                self.handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome::new(
                        "simulated output".into(),
                        outcome % 2 == 1,
                        None,
                    ),
                });
            }
        }
    }

    fn absorb(&mut self, event: EngineEvent) {
        if self.record_trace {
            let mut value = serde_json::to_value(&event).expect("serialize engine event");
            self.trace_ids.normalize(&mut value);
            let line = value.to_string();
            if std::env::var_os("SMELT_SIM_TRACE").is_some() {
                eprintln!("event {line}");
            }
            self.trace.push(line);
        }
        match event {
            EngineEvent::ToolEvaluationRequest {
                request_id,
                invocation_id,
                ..
            } => {
                self.pending.push(Pending::Evaluation {
                    request_id,
                    invocation_id,
                });
            }
            EngineEvent::RequestPermission {
                request_id,
                invocation_id,
                ..
            } => {
                assert_eq!(
                    self.verdicts.get(&invocation_id),
                    Some(&Verdict::Asked),
                    "the user is asked about a call that needs no permission"
                );
                self.pending.push(Pending::Permission {
                    request_id,
                    invocation_id,
                });
            }
            EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            } => {
                assert_eq!(
                    self.verdicts.get(&invocation_id),
                    Some(&Verdict::Allowed),
                    "a tool ran without being allowed to"
                );
                self.pending.push(Pending::Dispatch {
                    request_id,
                    invocation_id,
                    call_id,
                });
            }
            EngineEvent::Turn(protocol::TurnEvent::ToolStarted { invocation_id, .. }) => {
                let previous = self.set_tool_phase(invocation_id, ToolPhase::Started);
                assert!(
                    previous.is_none(),
                    "invocation {invocation_id:?} started twice"
                );
            }
            EngineEvent::Turn(protocol::TurnEvent::ToolFinished { invocation_id, .. }) => {
                // A cancel that lands while a request is still held finishes
                // the invocation without a preceding `ToolStarted`.
                let phase = self.set_tool_phase(invocation_id, ToolPhase::Settled);
                assert!(
                    phase != Some(ToolPhase::Settled),
                    "invocation {invocation_id:?} settled twice"
                );
            }
            EngineEvent::Turn(protocol::TurnEvent::ToolRejected { invocation_id, .. }) => {
                let previous = self.set_tool_phase(invocation_id, ToolPhase::Settled);
                assert!(
                    previous != Some(ToolPhase::Settled),
                    "invocation {invocation_id:?} settled twice"
                );
            }
            EngineEvent::Turn(protocol::TurnEvent::HistoryAppended { turn_id, delta }) => {
                self.expect_active(turn_id, "history append");
                self.apply_delta(delta);
            }
            EngineEvent::Turn(protocol::TurnEvent::HistoryUpdated { turn_id, update }) => {
                self.expect_active(turn_id, "history update");
                self.apply_delta(update);
            }
            EngineEvent::Turn(protocol::TurnEvent::Steered {
                turn_id,
                ids,
                delta,
            }) => {
                self.expect_active(turn_id, "steering");
                let text = serde_json::to_string(&delta.items).expect("serialize steered items");
                for id in ids {
                    self.answer(id, SteerAnswer::Steered);
                    let (_, marker) = self
                        .steers
                        .iter()
                        .find(|(steer, _)| *steer == id)
                        .expect("the engine committed a steer it was sent");
                    assert!(
                        text.contains(&format!("\"{marker} ")),
                        "steer {marker} was committed without its text: {text}"
                    );
                }
                self.apply_delta(delta);
            }
            EngineEvent::Turn(protocol::TurnEvent::Withdrawn { turn_id, ids }) => {
                self.expect_active(turn_id, "withdrawal");
                for id in ids {
                    self.answer(id, SteerAnswer::Withdrawn);
                }
            }
            EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                turn_id, history, ..
            }) => {
                self.expect_active(turn_id, "turn completion");
                if let Some(delta) = history {
                    self.apply_delta(delta);
                }
                self.active_turn = None;
            }
            EngineEvent::TurnPreparationError { turn_id, .. } => {
                self.expect_active(turn_id, "preparation error");
                self.active_turn = None;
            }
            EngineEvent::Turn(protocol::TurnEvent::TurnError { .. }) => {
                // An error notice precedes the turn's `TurnComplete`.
                assert!(
                    self.active_turn.is_some(),
                    "turn error arrived with no turn in flight"
                );
            }
            EngineEvent::Shutdown { reason } => {
                panic!("engine shut down unexpectedly: {reason:?}");
            }
            _ => {}
        }
    }

    /// Record `phase` for `invocation`, returning its previous phase.
    fn set_tool_phase(&mut self, invocation: InvocationId, phase: ToolPhase) -> Option<ToolPhase> {
        match self.tools.iter_mut().find(|(id, _)| *id == invocation) {
            Some((_, current)) => Some(std::mem::replace(current, phase)),
            None => {
                self.tools.push((invocation, phase));
                None
            }
        }
    }

    fn expect_active(&self, turn_id: u64, what: &str) {
        assert_eq!(
            self.active_turn,
            Some(turn_id),
            "{what} for turn {turn_id} while turn {:?} is in flight",
            self.active_turn
        );
    }

    /// Canonical deltas replace the history suffix starting at `first_index`
    /// and must not leave a gap.
    fn apply_delta(&mut self, delta: protocol::HistoryDelta) {
        let first = delta.first_index;
        assert!(
            first <= self.history.len(),
            "history delta starts at {first} but only {} items exist",
            self.history.len()
        );
        self.history.truncate(first);
        self.history.extend(delta.items);
    }
}

fn sim_tools() -> Vec<ToolDef> {
    let tool = |name: &str, execution_mode| ToolDef {
        name: name.into(),
        description: "simulated tool".into(),
        parameters: json!({"type": "object", "properties": {}}),
        modes: None,
        execution_mode,
        headless: true,
        asks: false,
        claude_code: None,
    };
    vec![
        tool(TOOL_NAMES[0], ToolExecutionMode::Concurrent),
        tool(TOOL_NAMES[1], ToolExecutionMode::Sequential),
        tool(TOOL_NAMES[2], ToolExecutionMode::Concurrent),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explore::SplitMix;
    use arbitrary::Unstructured;

    fn input(bytes: &[u8]) -> Input {
        Input::arbitrary(&mut Unstructured::new(bytes)).expect("decode simulation input")
    }

    fn scripted(policy: Policy, replies: Vec<ReplyBody>, ops: Vec<Op>) -> Input {
        Input {
            policy,
            replies: replies
                .into_iter()
                .map(|body| Reply {
                    body,
                    gated: false,
                    thinking: None,
                })
                .collect(),
            ops,
        }
    }

    const EAGER: Policy = Policy {
        evaluation: EvaluationPolicy::Allow,
        permission: PermissionPolicy::Approve,
        dispatch: DispatchPolicy::Succeed,
    };

    #[test]
    fn plain_turn_completes() {
        let _guard = crate::serial_test_guard();
        run(scripted(
            EAGER,
            vec![ReplyBody::Text { words: 2 }],
            vec![Op::Start { words: 1 }],
        ));
    }

    #[test]
    fn tool_turn_runs_tools_then_finishes() {
        let _guard = crate::serial_test_guard();
        let calls = vec![
            ToolCallSpec {
                tool: 0,
                id_reuse: false,
                args: Vec::new(),
            },
            ToolCallSpec {
                tool: 1,
                id_reuse: false,
                args: Vec::new(),
            },
            ToolCallSpec {
                tool: 3,
                id_reuse: false,
                args: Vec::new(),
            },
        ];
        run(scripted(
            EAGER,
            vec![
                ReplyBody::Tools { words: None, calls },
                ReplyBody::Text { words: 0 },
            ],
            vec![Op::Start { words: 0 }],
        ));
    }

    #[test]
    fn thinking_text_and_tool_arguments_replay_in_the_next_request() {
        let _guard = crate::serial_test_guard();
        let calls = vec![ToolCallSpec {
            tool: 0,
            id_reuse: false,
            args: vec![(1, Json::Int(7)), (2, Json::Str("a".into()))],
        }];
        let mut input = scripted(
            EAGER,
            vec![
                ReplyBody::Tools {
                    words: Some(1),
                    calls,
                },
                ReplyBody::Text { words: 0 },
            ],
            vec![Op::Start { words: 0 }],
        );
        input.replies[0].thinking = Some(0);
        let bodies = simulate(input, false, |sim| sim.wire.lock().unwrap().bodies.clone());
        assert_eq!(bodies.len(), 2, "{bodies:#?}");
        let messages = strip_cache_markers(&bodies[1]["messages"]);
        let assistant = &messages[1];
        assert_eq!(assistant["role"], "assistant");
        let content = assistant["content"].as_array().expect("assistant blocks");
        let kinds: Vec<&str> = content
            .iter()
            .map(|block| block["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(kinds, ["thinking", "text", "tool_use"], "{assistant:#}");
        assert_eq!(content[0]["thinking"], "word0");
        assert_eq!(content[0]["signature"], "sig-0");
        assert_eq!(content[1]["text"], "word0 word1");
        assert_eq!(content[2]["input"], json!({"k1": 7, "k2": "a"}));
    }

    #[test]
    fn held_tool_requests_resolve_during_settle() {
        let _guard = crate::serial_test_guard();
        let policy = Policy {
            evaluation: EvaluationPolicy::Hold,
            permission: PermissionPolicy::Hold,
            dispatch: DispatchPolicy::Hold,
        };
        let calls = vec![ToolCallSpec {
            tool: 2,
            id_reuse: false,
            args: Vec::new(),
        }];
        run(scripted(
            policy,
            vec![ReplyBody::Tools { words: None, calls }],
            vec![Op::Start { words: 0 }, Op::Cancel],
        ));
    }

    #[test]
    fn provider_failures_settle() {
        let _guard = crate::serial_test_guard();
        for status in [
            HttpFailure::BadRequest,
            HttpFailure::Unauthorized,
            HttpFailure::ContextWindow,
            HttpFailure::RateLimited,
            HttpFailure::ServerError,
            HttpFailure::Overloaded,
        ] {
            run(scripted(
                EAGER,
                vec![ReplyBody::Http { status }],
                vec![Op::Start { words: 0 }],
            ));
        }
    }

    #[test]
    fn generated_scenarios_replay_identically() {
        let _guard = crate::serial_test_guard();
        for seed in 0..120 {
            let bytes = SplitMix(seed).bytes(256);
            let first = trace(input(&bytes));
            let second = trace(input(&bytes));
            assert_eq!(first, second, "seed {seed} produced different traces");
        }
    }

    #[test]
    fn generated_scenarios_satisfy_every_oracle() {
        let _guard = crate::serial_test_guard();
        let mut failures = Vec::new();
        for seed in 0..400 {
            let bytes = SplitMix(seed).bytes(256);
            let scenario = input(&bytes);
            let outcome = std::panic::catch_unwind(|| run(scenario.clone()));
            if let Err(payload) = outcome {
                let message = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default();
                failures.push(format!("seed {seed}: {message}\n{scenario:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} failing seeds:\n{}",
            failures.len(),
            failures
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n")
        );
    }

    #[test]
    fn steering_during_a_tool_round_is_consumed_once() {
        let _guard = crate::serial_test_guard();
        let calls = vec![ToolCallSpec {
            tool: 0,
            id_reuse: false,
            args: Vec::new(),
        }];
        let mut input = scripted(
            EAGER,
            vec![
                ReplyBody::Tools { words: None, calls },
                ReplyBody::Text { words: 1 },
            ],
            vec![
                Op::Start { words: 0 },
                Op::Steer { words: 1 },
                Op::Pump { chunks: 200 },
            ],
        );
        input.replies[0].gated = true;
        let events = trace(input);
        assert!(
            events.iter().any(|line| line.starts_with("{\"Steered\"")),
            "the steered input was never consumed: {events:#?}"
        );
    }

    #[test]
    fn cancel_while_the_response_is_streaming_finishes_the_turn() {
        let _guard = crate::serial_test_guard();
        let mut input = scripted(
            EAGER,
            vec![ReplyBody::Text { words: 5 }],
            vec![Op::Start { words: 0 }, Op::Pump { chunks: 1 }, Op::Cancel],
        );
        input.replies[0].gated = true;
        run(input);
    }
}
