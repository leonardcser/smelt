//! Integration coverage for auxiliary engine asks and explicit model switches
//! across in-flight provider requests and concurrent or sequential tool waits.

use engine::EngineConfig;
use protocol::TurnEvent;
use protocol::{
    AgentMode, Content, EngineEvent, Message, ModelConfig, ModelTarget, ReasoningEffort,
    RequestRuntimeConfig, StartTurnPayload, ToolDef, ToolExecutionMode, ToolMetadata, UiCommand,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

const TOOL_NAME: &str = "needs_engine_ask";
const TOOL_CALL_ID: &str = "needs_engine_ask:1";
const PARALLEL_TOOL_A: &str = "parallel_a";
const PARALLEL_TOOL_B: &str = "parallel_b";
const PARALLEL_CALL_A: &str = "parallel_a:1";
const PARALLEL_CALL_B: &str = "parallel_b:1";
const TEST_DEADLINE: Duration = Duration::from_secs(30);

fn primary_turn_sse() -> String {
    let block_start = format!(
        r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{TOOL_CALL_ID}","name":"{TOOL_NAME}","input":{{}}}}}}"#
    );
    let events: Vec<&str> = vec![
        r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"x","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
        &block_start,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":12}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    sse(&events)
}

fn parallel_tools_sse() -> String {
    let block_a = format!(
        r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{PARALLEL_CALL_A}","name":"{PARALLEL_TOOL_A}","input":{{}}}}}}"#
    );
    let block_b = format!(
        r#"{{"type":"content_block_start","index":1,"content_block":{{"type":"tool_use","id":"{PARALLEL_CALL_B}","name":"{PARALLEL_TOOL_B}","input":{{}}}}}}"#
    );
    let events: Vec<&str> = vec![
        r#"{"type":"message_start","message":{"id":"m-parallel","type":"message","role":"assistant","content":[],"model":"x","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
        &block_a,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        &block_b,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":12}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    sse(&events)
}

fn aux_text_sse() -> String {
    let events: Vec<&str> = vec![
        r#"{"type":"message_start","message":{"id":"m2","type":"message","role":"assistant","content":[],"model":"x","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"sub-answer"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    sse(&events)
}

fn sse(events: &[&str]) -> String {
    let mut body = String::new();
    for ev in events {
        body.push_str("data: ");
        body.push_str(ev);
        body.push_str("\n\n");
    }
    body
}

async fn read_json_request(sock: &mut tokio::net::TcpStream) -> serde_json::Value {
    let mut buf = [0u8; 8192];
    let mut accumulated = Vec::new();
    let header_end = loop {
        let read = sock.read(&mut buf).await.unwrap();
        assert!(read > 0, "connection closed before request headers");
        accumulated.extend_from_slice(&buf[..read]);
        if let Some(end) = accumulated
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
        {
            break end;
        }
    };
    let headers = String::from_utf8_lossy(&accumulated[..header_end]);
    let content_len = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .expect("request content-length");
    while accumulated.len().saturating_sub(header_end) < content_len {
        let read = sock.read(&mut buf).await.unwrap();
        assert!(read > 0, "connection closed before request body");
        accumulated.extend_from_slice(&buf[..read]);
    }
    serde_json::from_slice(&accumulated[header_end..header_end + content_len]).unwrap()
}

async fn write_sse_response(sock: &mut tokio::net::TcpStream, body: &str) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(header.as_bytes()).await.unwrap();
    sock.write_all(body.as_bytes()).await.unwrap();
    sock.flush().await.unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ResponseSteeringCase {
    HookOnly,
    ProviderAndHook,
    Withdrawn,
    DroppedReply,
    /// A note instead of a steer: the turn ends without reading it.
    Note,
}

impl ResponseSteeringCase {
    fn starts_another_request(self) -> bool {
        !matches!(self, Self::Withdrawn | Self::Note)
    }
}

/// Awaits `wait` while taking the engine's output, as a host does; the engine
/// waits for each host call it makes to be answered or dropped.
async fn while_receiving<T>(
    handle: &mut engine::EngineHandle,
    wait: impl std::future::Future<Output = T>,
) -> T {
    tokio::select! {
        biased;
        value = wait => value,
        () = async { while handle.recv().await.is_some() {} } => panic!("engine stopped"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn response_callback_steering_commits_answer_before_follow_ups() {
    for case in [
        ResponseSteeringCase::HookOnly,
        ResponseSteeringCase::ProviderAndHook,
        ResponseSteeringCase::Withdrawn,
        ResponseSteeringCase::DroppedReply,
        ResponseSteeringCase::Note,
    ] {
        tokio::time::timeout(TEST_DEADLINE, check_response_callback_steering(case))
            .await
            .unwrap_or_else(|_| panic!("response steering stalled: {case:?}"));
    }
}

async fn check_response_callback_steering(case: ResponseSteeringCase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut first).await;
        let body = aux_text_sse();
        let split = body.find("data: {\"type\":\"message_delta\"").unwrap();
        first.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
        let prefix = &body[..split];
        first
            .write_all(format!("{:X}\r\n{prefix}\r\n", prefix.len()).as_bytes())
            .await
            .unwrap();
        let (mut barrier, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut barrier).await;
        write_sse_response(&mut barrier, &aux_text_sse()).await;
        release_rx.await.unwrap();
        let suffix = &body[split..];
        first
            .write_all(format!("{:X}\r\n{suffix}\r\n0\r\n\r\n", suffix.len()).as_bytes())
            .await
            .unwrap();
        let (mut barrier, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut barrier).await;
        write_sse_response(&mut barrier, &aux_text_sse()).await;
        if !case.starts_another_request() {
            return None;
        }
        let (mut next, _) = listener.accept().await.unwrap();
        let request = read_json_request(&mut next).await;
        write_sse_response(
            &mut next,
            &aux_text_sse().replace("sub-answer", "final-answer"),
        )
        .await;
        Some(request)
    });
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let target = ModelTarget {
        model: "test-model".into(),
        api_base: format!("http://{addr}"),
        api_key: "test-key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig::default(),
        agent: None,
    };
    let runtime = RequestRuntimeConfig {
        request_audit: protocol::RequestAuditMode::Off,
        ..Default::default()
    };
    let barrier = |id| {
        UiCommand::EngineAsk(Box::new(protocol::AskTask {
            id,
            system: "command barrier".into(),
            messages: vec![Message::user(Content::text("ack"))],
            target: target.clone(),
            request_config: runtime,
            response_format: None,
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            tools: Vec::new(),
            mode: protocol::AgentMode::default(),
            session_id: "sess".into(),
            stream: false,
            visible_retries: false,
            inherited: None,
            reply: protocol::AskReply::Any,
        }))
    };
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}
    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("initial request")),
        mode: AgentMode::read(),
        model_target: target.clone(),
        request_config: runtime,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));
    let mut release = Some(release_tx);
    let mut reply = None;
    let mut first_delta = true;
    let mut callbacks = 0;
    let mut history = vec![protocol::HistoryItem::user(Content::text(
        "initial request",
    ))];
    let mut withdrawn = Vec::new();
    loop {
        match handle.recv_output().await {
            Some(engine::EngineOutput::HostCall(engine::HostCall::PrepareRequest {
                reply,
                ..
            })) => {
                reply
                    .send(smelt_kernel::RequestDecision::Continue.into())
                    .unwrap();
            }
            Some(engine::EngineOutput::HostCall(engine::HostCall::ProviderResponse {
                reply: response,
                ..
            })) => {
                callbacks += 1;
                if callbacks == 1 {
                    handle.send(if case == ResponseSteeringCase::Note {
                        UiCommand::AppendHistoryItem {
                            append: protocol::HistoryAppend::append(protocol::HistoryItem::note(
                                protocol::HistoryNote::notice("unread"),
                            )),
                        }
                    } else {
                        UiCommand::Steer {
                            id: protocol::SteerId::new(1),
                            input: protocol::StartTurnInput::user(Content::text("hook follow-up")),
                        }
                    });
                    if case == ResponseSteeringCase::Withdrawn {
                        handle.send(UiCommand::Withdraw {
                            ids: vec![protocol::SteerId::new(1)],
                        });
                    }
                    handle.send(barrier(2));
                    reply = Some(response);
                } else {
                    response.send(None).unwrap();
                }
            }
            Some(engine::EngineOutput::Event(event)) => match event {
                EngineEvent::Turn(TurnEvent::TextDelta { .. }) if first_delta => {
                    first_delta = false;
                    if case == ResponseSteeringCase::ProviderAndHook {
                        handle.send(UiCommand::Steer {
                            id: protocol::SteerId::new(2),
                            input: protocol::StartTurnInput::user(Content::text(
                                "provider follow-up",
                            )),
                        });
                    }
                    handle.send(barrier(1));
                }
                EngineEvent::EngineAskResponse { id: 1, .. } => {
                    release.take().unwrap().send(()).unwrap();
                }
                EngineEvent::EngineAskResponse { id: 2, .. } => {
                    let response = reply.take().unwrap();
                    if case != ResponseSteeringCase::DroppedReply {
                        response.send(None).unwrap();
                    }
                }
                EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })
                | EngineEvent::Turn(TurnEvent::Steered { delta, .. }) => {
                    assert_eq!(delta.first_index, history.len(), "{case:?}");
                    history.extend(delta.items);
                }
                EngineEvent::Turn(TurnEvent::HistoryUpdated { update, .. }) => {
                    history.truncate(update.first_index);
                    history.extend(update.items);
                }
                EngineEvent::Turn(TurnEvent::Withdrawn { ids, .. }) => withdrawn.extend(ids),
                EngineEvent::Turn(TurnEvent::ResponseDraftRejected) => {
                    panic!("valid answer was rejected: {case:?}")
                }
                EngineEvent::Turn(TurnEvent::TurnError { message, .. }) => {
                    panic!("{message}")
                }
                EngineEvent::Turn(TurnEvent::TurnComplete {
                    history: update, ..
                }) => {
                    if let Some(update) = update {
                        history.truncate(update.first_index);
                        history.extend(update.items);
                    }
                    break;
                }
                _ => {}
            },
            _ => panic!("unexpected engine output"),
        }
    }
    let expected_withdrawn = if case == ResponseSteeringCase::Withdrawn {
        vec![protocol::SteerId::new(1)]
    } else {
        Vec::new()
    };
    assert_eq!(withdrawn, expected_withdrawn, "{case:?}");
    let mut expected = vec![
        (protocol::Role::User, "initial request"),
        (protocol::Role::Assistant, "sub-answer"),
    ];
    if case == ResponseSteeringCase::ProviderAndHook {
        expected.push((protocol::Role::User, "provider follow-up"));
    }
    if case.starts_another_request() {
        expected.extend([
            (protocol::Role::User, "hook follow-up"),
            (protocol::Role::Assistant, "final-answer"),
        ]);
    }
    let actual: Vec<_> = protocol::history_to_messages(&history)
        .iter()
        .map(|message| {
            (
                message.role,
                message
                    .content
                    .as_ref()
                    .unwrap()
                    .text_content()
                    .into_owned(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|(role, text)| (*role, text.to_string()))
            .collect::<Vec<_>>(),
        "{case:?}"
    );
    let next = server.await.unwrap();
    if let Some(next) = next {
        let messages = next["messages"].to_string();
        let mut previous = None;
        for (_, text) in &expected[..expected.len() - 1] {
            let position = messages
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}: {messages}"));
            assert!(
                previous.is_none_or(|previous| previous < position),
                "{messages}"
            );
            previous = Some(position);
        }
    }
}

/// Accepts connections in a loop. Request #0 is the main turn (returns
/// a tool_use); every subsequent request is treated as an EngineAsk and
/// gets a plain text response.
async fn run_server(
    listener: TcpListener,
    counter: Arc<AtomicUsize>,
    request_tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
) {
    loop {
        let (mut sock, _) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => return,
        };
        let counter = counter.clone();
        let request_tx = request_tx.clone();
        tokio::spawn(async move {
            let _ = request_tx.send(read_json_request(&mut sock).await);
            let request_index = counter.fetch_add(1, Ordering::SeqCst);
            let body = if request_index == 0 {
                primary_turn_sse()
            } else {
                aux_text_sse()
            };
            write_sse_response(&mut sock, &body).await;
        });
    }
}

/// Answer the host's permission evaluation for a dispatcher tool.
fn allow_evaluation(handle: &engine::EngineHandle, request_id: u64) {
    handle.send(UiCommand::ToolEvaluationResponse {
        request_id,
        evaluation: protocol::ToolEvaluation::default(),
    });
}

struct BlockingTools {
    releases: HashMap<String, Arc<Semaphore>>,
}

impl smelt_kernel::Tools for BlockingTools {
    fn definitions(&self) -> Vec<smelt_llm::ToolDefinition> {
        Vec::new()
    }

    fn execution(&self, name: &str) -> Option<protocol::ToolExecutionMode> {
        self.releases
            .contains_key(name)
            .then_some(protocol::ToolExecutionMode::Concurrent)
    }

    fn call<'a>(
        &'a self,
        call: &'a smelt_kernel::ToolCall,
    ) -> futures_util::future::BoxFuture<'a, smelt_kernel::ToolResult> {
        Box::pin(async move {
            let Some(release) = self.releases.get(&call.name) else {
                return protocol::ToolOutcome::error(format!("tool not found: {}", call.name))
                    .into();
            };
            let _permit = release.acquire().await.expect("tool release semaphore");
            protocol::ToolOutcome::ok(format!("{} finished", call.name)).into()
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn engine_ask_during_tool_execution_is_not_silently_dropped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let req_counter = Arc::new(AtomicUsize::new(0));
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(run_server(listener, req_counter.clone(), request_tx));

    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let target = ModelTarget {
        model: "test-model".into(),
        api_base: format!("http://{addr}"),
        api_key: "test-key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig {
            max_tokens: Some(4096),
            ..ModelConfig::default()
        },
        agent: None,
    };

    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));

    loop {
        match handle.recv().await {
            Some(EngineEvent::Ready) => break,
            Some(_) => continue,
            None => panic!("engine closed before Ready"),
        }
    }

    // Register the tool as a Lua-defined tool with no hooks - classify
    // pushes it straight to `pending_tools` and emits ToolDispatch.
    let tool = ToolDef {
        name: TOOL_NAME.into(),
        description: "calls smelt.engine.ask while executing".into(),
        parameters: serde_json::json!({"type":"object","properties":{}}),
        modes: None,
        execution_mode: ToolExecutionMode::Concurrent,
        headless: true,
        asks: false,
        claude_code: None,
    };

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("go")),
        mode: AgentMode::read(),
        model_target: target.clone(),
        request_config: RequestRuntimeConfig::default(),
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: vec![tool],
    })));

    // Pose as the Lua host: on ToolDispatch, simulate a Lua tool that sends
    // EngineAsk and waits for EngineAskResponse before returning ToolResult.
    let ask_id: u64 = 0xDEAD_BEEF;
    let ask_target = ModelTarget {
        model: "ask-model".into(),
        config: ModelConfig {
            max_tokens: Some(333),
            input_cost: Some(4.5),
            ..Default::default()
        },
        ..target.clone()
    };
    let switched_target = ModelTarget {
        model: "switched-model".into(),
        config: ModelConfig {
            max_tokens: Some(777),
            tool_calling: Some(false),
            ..Default::default()
        },
        ..target.clone()
    };
    let mut sent_engine_ask = false;
    let mut got_response = false;
    let mut turn_completed = false;
    let mut tool_dispatch: Option<(u64, protocol::InvocationId)> = None;

    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    handle.send(UiCommand::ToolEvaluationResponse {
                        request_id,
                        evaluation: protocol::ToolEvaluation {
                            decision: protocol::Decision::Allow,
                            metadata: ToolMetadata::default(),
                        },
                    });
                }
                Some(EngineEvent::ToolDispatch {
                    request_id,
                    invocation_id,
                    call_id,
                    ..
                }) => {
                    assert_eq!(call_id, TOOL_CALL_ID);
                    tool_dispatch = Some((request_id, invocation_id));
                    if !sent_engine_ask {
                        sent_engine_ask = true;
                        handle.send(UiCommand::SetTurnModel {
                            target: Box::new(switched_target.clone()),
                            system_prompt: "switched system".into(),
                        });
                        handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
                            id: ask_id,
                            system: "sub-system".into(),
                            messages: vec![Message::user(Content::text("sub-q"))],
                            target: ask_target.clone(),
                            request_config: RequestRuntimeConfig::default(),
                            response_format: None,
                            reasoning_effort: ReasoningEffort::Off,
                            fast_mode: false,
                            tools: Vec::new(),
                            mode: protocol::AgentMode::default(),
                            session_id: "sess".into(),
                            stream: false,
                            visible_retries: false,
                            inherited: None,
                            reply: protocol::AskReply::Any,
                        })));
                    }
                }
                Some(EngineEvent::EngineAskResponse { id, .. }) if id == ask_id => {
                    got_response = true;
                    // Unblock the tool so the engine can complete its turn.
                    if let Some((request_id, invocation_id)) = tool_dispatch {
                        handle.send(UiCommand::ToolResult {
                            request_id,
                            invocation_id,
                            call_id: TOOL_CALL_ID.into(),
                            outcome: protocol::ToolOutcome::ok("tool finished"),
                        });
                    }
                }
                Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => {
                    turn_completed = true;
                    break;
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(_) => {}
                None => panic!("engine stopped before turn completion"),
            }
        }
    })
    .await
    .expect("concurrent tool turn completion");

    server.abort();

    assert!(
        sent_engine_ask,
        "test never received ToolDispatch - the test plumbing is broken \
         before the bug under test is exercised"
    );
    assert!(
        got_response,
        "EngineAsk sent during tool execution must produce EngineAskResponse"
    );
    assert!(
        turn_completed,
        "turn did not complete after the tool result"
    );
    let requests: Vec<_> = std::iter::from_fn(|| request_rx.try_recv().ok()).collect();
    let ask_request = requests
        .iter()
        .find(|request| request["model"] == "ask-model")
        .expect("EngineAsk should dispatch its own complete target");
    assert_eq!(ask_request["max_tokens"], 333);
    let switched_request = requests
        .iter()
        .find(|request| request["model"] == "switched-model")
        .expect("the request after concurrent tool execution should use the switched target");
    assert_eq!(switched_request["max_tokens"], 777);
    assert!(
        switched_request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)),
        "tool-calling capability must come from the switched target: {switched_request}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn queued_message_during_streamed_tool_call_is_acknowledged_after_tool_finishes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (draft_streamed_tx, draft_streamed_rx) = tokio::sync::oneshot::channel();
    let (finish_response_tx, finish_response_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut first).await;
        let body = primary_turn_sse();
        let split = body
            .find("data: {\"type\":\"message_delta\"")
            .expect("primary response message delta");
        first
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let prefix = &body[..split];
        first
            .write_all(format!("{:X}\r\n{prefix}\r\n", prefix.len()).as_bytes())
            .await
            .unwrap();
        first.flush().await.unwrap();
        draft_streamed_tx.send(()).unwrap();

        let (mut barrier, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut barrier).await;
        write_sse_response(&mut barrier, &aux_text_sse()).await;

        finish_response_rx.await.unwrap();
        let suffix = &body[split..];
        first
            .write_all(format!("{:X}\r\n{suffix}\r\n0\r\n\r\n", suffix.len()).as_bytes())
            .await
            .unwrap();
        first.flush().await.unwrap();

        let (mut second, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut second).await;
        write_sse_response(&mut second, &aux_text_sse()).await;
    });

    let release_tool = Arc::new(Semaphore::new(0));
    let dispatcher = BlockingTools {
        releases: HashMap::from([(TOOL_NAME.to_string(), Arc::clone(&release_tool))]),
    };
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let target = ModelTarget {
        model: "test-model".into(),
        api_base: format!("http://{addr}"),
        api_key: "test-key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig::default(),
        agent: None,
    };
    let mut handle = engine::start(config, Box::new(dispatcher));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("read it")),
        mode: AgentMode::read(),
        model_target: target.clone(),
        request_config: RequestRuntimeConfig::default(),
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));

    while_receiving(&mut handle, draft_streamed_rx)
        .await
        .unwrap();
    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(3),
        input: protocol::StartTurnInput::user(Content::text("queued follow-up"))
            .with_sent_at_ms(1_742_567_823_000),
    });
    let barrier_id = 0xA11CE;
    handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: barrier_id,
        system: "command barrier".into(),
        messages: vec![Message::user(Content::text("ack"))],
        target,
        request_config: RequestRuntimeConfig::default(),
        response_format: None,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        tools: Vec::new(),
        mode: protocol::AgentMode::default(),
        session_id: "sess".into(),
        stream: false,
        visible_retries: false,
        inherited: None,
        reply: protocol::AskReply::Any,
    })));
    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::EngineAskResponse { id, .. }) if id == barrier_id => break,
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before processing the command barrier"),
            }
        }
    })
    .await
    .expect("engine should consume steering before the provider response completes");
    finish_response_tx.send(()).unwrap();

    let mut lifecycle = Vec::new();
    tokio::time::timeout(TEST_DEADLINE, async {
        while lifecycle.len() < 2 {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::ToolStarted { call_id, .. }))
                    if call_id == TOOL_CALL_ID =>
                {
                    lifecycle.push("tool_started");
                    release_tool.add_permits(1);
                }
                Some(EngineEvent::Turn(TurnEvent::ToolFinished { call_id, .. }))
                    if call_id == TOOL_CALL_ID =>
                {
                    lifecycle.push("tool_finished");
                }
                Some(EngineEvent::Turn(TurnEvent::Steered { delta, .. })) => {
                    assert!(matches!(delta.items.as_slice(),
                        [protocol::HistoryItem::User { content, .. }]
                            if content.text_content() == "queued follow-up"
                    ));
                    lifecycle.push("steered");
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before queued message was acknowledged"),
            }
        }
    })
    .await
    .expect("streamed tool and queued-message acknowledgement");

    assert_eq!(
        lifecycle,
        ["tool_started", "tool_finished"],
        "queued input must not be acknowledged between a streamed tool draft and its execution"
    );

    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::Steered { turn_id, delta, .. })) => {
                    assert_eq!(turn_id, 1);
                    assert!(matches!(
                        delta.items.as_slice(),
                        [protocol::HistoryItem::User {
                            content,
                            sent_at_ms: Some(1_742_567_823_000),
                            ..
                        }] if content.text_content() == "queued follow-up"
                    ));
                    break;
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before queued message was acknowledged"),
            }
        }
    })
    .await
    .expect("queued message acknowledgement after tool completion");
    while_receiving(&mut handle, server).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn queued_message_is_acknowledged_after_all_parallel_tools_finish() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut first).await;
        write_sse_response(&mut first, &parallel_tools_sse()).await;

        let (mut second, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut second).await;
        write_sse_response(&mut second, &aux_text_sse()).await;
    });

    let release_a = Arc::new(Semaphore::new(0));
    let release_b = Arc::new(Semaphore::new(0));
    let dispatcher = BlockingTools {
        releases: HashMap::from([
            (PARALLEL_TOOL_A.to_string(), Arc::clone(&release_a)),
            (PARALLEL_TOOL_B.to_string(), Arc::clone(&release_b)),
        ]),
    };
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let target = ModelTarget {
        model: "test-model".into(),
        api_base: format!("http://{addr}"),
        api_key: "test-key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig::default(),
        agent: None,
    };
    let mut handle = engine::start(config, Box::new(dispatcher));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("run both")),
        mode: AgentMode::read(),
        model_target: target,
        request_config: RequestRuntimeConfig::default(),
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));

    let expected_calls = HashSet::from([PARALLEL_CALL_A, PARALLEL_CALL_B]);
    let mut started = HashSet::new();
    tokio::time::timeout(TEST_DEADLINE, async {
        while started.len() < expected_calls.len() {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::ToolStarted { call_id, .. }))
                    if expected_calls.contains(call_id.as_str()) =>
                {
                    started.insert(call_id);
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before tools started"),
            }
        }
    })
    .await
    .expect("parallel tools should start");

    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(4),
        input: protocol::StartTurnInput::user(Content::text("queued follow-up")),
    });
    release_a.add_permits(1);
    release_b.add_permits(1);

    let mut lifecycle = Vec::new();
    let mut finished = HashSet::new();
    tokio::time::timeout(TEST_DEADLINE, async {
        while lifecycle.len() < 3 {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::ToolFinished { call_id, .. }))
                    if expected_calls.contains(call_id.as_str()) =>
                {
                    assert!(finished.insert(call_id), "tool finished more than once");
                    lifecycle.push("tool_finished");
                }
                Some(EngineEvent::Turn(TurnEvent::Steered { delta, .. })) => {
                    assert!(matches!(delta.items.as_slice(),
                        [protocol::HistoryItem::User { content, .. }]
                            if content.text_content() == "queued follow-up"
                    ));
                    lifecycle.push("steered");
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before queued message was acknowledged"),
            }
        }
    })
    .await
    .expect("tool completion and queued-message acknowledgement");

    assert_eq!(
        lifecycle,
        ["tool_finished", "tool_finished", "steered"],
        "queued input must remain queued until every parallel tool is visibly finished"
    );

    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    panic!("turn failed: {message}")
                }
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before turn completion"),
            }
        }
    })
    .await
    .expect("turn should complete");
    server.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn chat_reasoning_replay_tracks_model_switches_during_tool_execution() {
    for execution_mode in [ToolExecutionMode::Concurrent, ToolExecutionMode::Sequential] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for step in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                requests.push(read_json_request(&mut socket).await);
                let delta = if step < 2 {
                    serde_json::json!({
                        "reasoning_content": if step == 0 { "original thought" } else { "next thought" },
                        "tool_calls": [{"index": 0, "id": format!("{TOOL_CALL_ID}-{step}"), "type": "function", "function": {
                            "name": TOOL_NAME, "arguments": serde_json::json!({"step": step}).to_string(),
                        }}],
                    })
                } else {
                    serde_json::json!({"content": "done"})
                };
                let body = format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": delta}]}),
                    serde_json::json!({"choices": [{"delta": {}, "finish_reason": if step < 2 { "tool_calls" } else { "stop" }}]})
                );
                write_sse_response(&mut socket, &body).await;
            }
            requests
        });
        let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
        let target = ModelTarget {
            model: "original-model".into(),
            api_base: format!("http://{addr}"),
            api_key: "test-only".into(),
            provider_type: "openai-compatible".into(),
            provider: "openai-compatible".into(),
            config: ModelConfig::default(),
            agent: None,
        };
        let next_target = ModelTarget {
            model: "next-model".into(),
            ..target.clone()
        };
        let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
        loop {
            match handle.recv().await {
                Some(EngineEvent::Ready) => break,
                Some(_) => {}
                None => panic!("engine stopped before ready"),
            }
        }
        handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
            turn_id: 1,
            input: protocol::StartTurnInput::user(Content::text("go")),
            mode: AgentMode::read(),
            model_target: target,
            request_config: RequestRuntimeConfig { request_audit: protocol::RequestAuditMode::Off, ..Default::default() },
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            control_env: Default::default(),
            history: Default::default(),
            session_id: "sess".into(),
            artifact_dir: PathBuf::from("/tmp"),
            ephemeral: false,
                native_prompt: Default::default(),
            audience: protocol::Audience::INTERACTIVE,
            system_prompt: "test system".into(),
            tools: vec![ToolDef {
                name: TOOL_NAME.into(),
                description: "probe reasoning replay across a model switch".into(),
                parameters: serde_json::json!({"type": "object", "properties": {"step": {"type": "integer"}}}),
                modes: None,
                execution_mode,
                headless: true,
                asks: false,
                claude_code: None,
            }],
        })));
        let mut dispatched = 0;
        let mut recorded = Vec::new();
        tokio::time::timeout(TEST_DEADLINE, async {
            loop {
                match handle.recv().await {
                    Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                        handle.send(UiCommand::ToolEvaluationResponse {
                            request_id,
                            evaluation: protocol::ToolEvaluation {
                                decision: protocol::Decision::Allow,
                                metadata: ToolMetadata::default(),
                            },
                        });
                    }
                    Some(EngineEvent::ToolDispatch {
                        request_id,
                        invocation_id,
                        call_id,
                        ..
                    }) => {
                        if dispatched == 0 {
                            handle.send(UiCommand::SetTurnModel {
                                target: Box::new(next_target.clone()),
                                system_prompt: "next system".into(),
                            });
                        }
                        dispatched += 1;
                        handle.send(UiCommand::ToolResult {
                            request_id,
                            invocation_id,
                            call_id,
                            outcome: protocol::ToolOutcome::ok(format!(
                                "step {dispatched} finished"
                            )),
                        });
                    }
                    Some(EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })) => {
                        for item in delta.items.iter() {
                            if let protocol::HistoryItem::Assistant(step) = item {
                                if let Some(reasoning) = &step.reasoning {
                                    recorded.push((
                                        reasoning.clone(),
                                        step.reasoning_blocks[0].data["origin"]["model"]
                                            .as_str()
                                            .unwrap()
                                            .to_owned(),
                                    ));
                                }
                            }
                        }
                    }
                    Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
                    Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                        panic!("turn failed: {message}")
                    }
                    Some(_) => {}
                    None => panic!("engine stopped before turn completion"),
                }
            }
        })
        .await
        .expect("model-switch tool flow should finish");
        let requests = server.await.unwrap();
        assert_eq!(dispatched, 2);
        assert_eq!(requests[0]["model"], "original-model");
        assert_eq!(requests[1]["model"], "next-model");
        assert!(requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message.get("reasoning_content").is_none()));
        assert_eq!(requests[2]["model"], "next-model");
        let messages = requests[2]["messages"].as_array().unwrap();
        let assistants: Vec<_> = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 2);
        assert!(assistants[0].get("reasoning_content").is_none());
        assert_eq!(assistants[1]["reasoning_content"], "next thought");
        for (step, assistant) in assistants.iter().enumerate() {
            assert!(messages.iter().any(|message| message["role"] == "tool"
                && message["tool_call_id"] == assistant["tool_calls"][0]["id"]
                && message["content"] == format!("step {} finished", step + 1)));
        }
        assert_eq!(
            recorded,
            [
                ("original thought".into(), "original-model".into()),
                ("next thought".into(), "next-model".into())
            ]
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn model_switch_during_in_flight_request_applies_at_next_request_boundary() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (first_request_tx, first_request_rx) = tokio::sync::oneshot::channel();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
    let (second_request_tx, second_request_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        first_request_tx
            .send(read_json_request(&mut first).await)
            .unwrap();
        release_first_rx.await.unwrap();
        write_sse_response(&mut first, &aux_text_sse()).await;

        let (mut second, _) = listener.accept().await.unwrap();
        second_request_tx
            .send(read_json_request(&mut second).await)
            .unwrap();
        write_sse_response(&mut second, &aux_text_sse()).await;
    });

    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let original_target = ModelTarget {
        model: "original-model".into(),
        api_base: format!("http://{addr}"),
        api_key: "original-key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig {
            max_tokens: Some(111),
            ..Default::default()
        },
        agent: None,
    };
    let switched_target = ModelTarget {
        model: "next-model".into(),
        api_key: "next-key".into(),
        config: ModelConfig {
            max_tokens: Some(222),
            supports_reasoning: Some(true),
            ..Default::default()
        },
        ..original_target.clone()
    };
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("first")),
        mode: AgentMode::read(),
        model_target: original_target,
        request_config: RequestRuntimeConfig {
            request_audit: protocol::RequestAuditMode::Off,
            ..Default::default()
        },
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));

    let first_request = while_receiving(&mut handle, first_request_rx)
        .await
        .unwrap();
    assert_eq!(first_request["model"], "original-model");
    assert_eq!(first_request["max_tokens"], 111);
    handle.send(UiCommand::SetTurnModel {
        target: Box::new(switched_target),
        system_prompt: "switched system with Lua fragment".into(),
    });
    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(5),
        input: protocol::StartTurnInput::user(Content::text("use the new target")),
    });
    release_first_tx.send(()).unwrap();

    let second_request = while_receiving(&mut handle, second_request_rx)
        .await
        .unwrap();
    assert_eq!(second_request["model"], "next-model");
    assert_eq!(second_request["max_tokens"], 222);
    assert_eq!(
        second_request["system"][0]["text"],
        "switched system with Lua fragment"
    );

    loop {
        match handle.recv().await {
            Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
            Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                panic!("turn failed: {message}")
            }
            Some(_) => {}
            None => panic!("engine stopped before turn completion"),
        }
    }
    server.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn updates_during_sequential_tool_wait_apply_after_tool_finishes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(run_server(listener, counter, request_tx));
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let original_target = ModelTarget {
        model: "sequential-original".into(),
        api_base: format!("http://{addr}"),
        api_key: "key".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "anthropic-compatible".into(),
        config: ModelConfig::default(),
        agent: None,
    };
    let switched_target = ModelTarget {
        model: "sequential-next".into(),
        config: ModelConfig {
            max_tokens: Some(654),
            ..Default::default()
        },
        ..original_target.clone()
    };
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}
    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("go")),
        mode: AgentMode::read(),
        model_target: original_target,
        request_config: RequestRuntimeConfig::default(),
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: Default::default(),
        session_id: "sess".into(),
        artifact_dir: PathBuf::from("/tmp"),
        ephemeral: false,
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        system_prompt: "test system".into(),
        tools: vec![ToolDef {
            name: TOOL_NAME.into(),
            description: "sequential target switch".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
            modes: None,
            execution_mode: ToolExecutionMode::Sequential,
            headless: true,
            asks: false,
            claude_code: None,
        }],
    })));

    let mut lifecycle = Vec::new();
    loop {
        match tokio::time::timeout(TEST_DEADLINE, handle.recv())
            .await
            .expect("sequential turn event")
        {
            Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                handle.send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: protocol::ToolEvaluation {
                        decision: protocol::Decision::Allow,
                        metadata: ToolMetadata::default(),
                    },
                });
            }
            Some(EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            }) => {
                handle.send(UiCommand::SetTurnModel {
                    target: Box::new(switched_target.clone()),
                    system_prompt: "sequential switched system".into(),
                });
                handle.send(UiCommand::Steer {
                    id: protocol::SteerId::new(6),
                    input: protocol::StartTurnInput::user(Content::text("queued during tool")),
                });
                handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome::ok("done"),
                });
            }
            Some(EngineEvent::Turn(TurnEvent::ToolFinished { call_id, .. }))
                if call_id == TOOL_CALL_ID =>
            {
                lifecycle.push("tool_finished");
            }
            Some(EngineEvent::Turn(TurnEvent::Steered { delta, .. })) => {
                assert!(matches!(delta.items.as_slice(),
                    [protocol::HistoryItem::User { content, .. }]
                        if content.text_content() == "queued during tool"
                ));
                lifecycle.push("steered");
            }
            Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
            Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                panic!("turn failed: {message}")
            }
            Some(_) => {}
            None => panic!("engine stopped before turn completion"),
        }
    }
    server.abort();

    assert_eq!(
        lifecycle,
        ["tool_finished", "steered"],
        "queued input must remain queued during a sequential tool wait"
    );
    let requests: Vec<_> = std::iter::from_fn(|| request_rx.try_recv().ok()).collect();
    let next_request = requests
        .iter()
        .find(|request| request["model"] == "sequential-next")
        .expect("follow-up request should use switched sequential target");
    assert_eq!(next_request["max_tokens"], 654);
    assert_eq!(
        next_request["system"][0]["text"],
        "sequential switched system"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn engine_ask_without_an_answer_reports_an_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = read_json_request(&mut sock).await;
        let events: Vec<&str> = vec![
            r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"x","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null},"usage":{"output_tokens":0}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        write_sse_response(&mut sock, &sse(&events)).await;
    });
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}
    handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: 7,
        system: "side question".into(),
        messages: vec![Message::user(Content::text("what changed?"))],
        target: ModelTarget {
            model: "test-model".into(),
            api_base: format!("http://{addr}"),
            api_key: "test-key".into(),
            provider_type: "anthropic-compatible".into(),
            provider: "anthropic-compatible".into(),
            config: ModelConfig::default(),
            agent: None,
        },
        request_config: RequestRuntimeConfig {
            request_audit: protocol::RequestAuditMode::Off,
            ..Default::default()
        },
        response_format: None,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        tools: Vec::new(),
        mode: protocol::AgentMode::default(),
        session_id: "sess".into(),
        stream: true,
        visible_retries: false,
        inherited: None,
        reply: protocol::AskReply::Any,
    })));
    let (message, error) = tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            if let Some(EngineEvent::EngineAskResponse {
                id: 7,
                message,
                error,
            }) = handle.recv().await
            {
                return (message, error);
            }
        }
    })
    .await
    .expect("empty engine ask must still answer");
    assert!(message.is_none());
    let error = error.expect("empty answer is an error");
    assert_eq!(error.kind, protocol::ModelErrorKind::EmptyAnswer);
    assert!(
        error.message.starts_with("The model returned no answer"),
        "{}",
        error.message
    );
}

#[tokio::test(flavor = "current_thread")]
async fn text_only_ask_denies_tool_calls_and_answers_in_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for body in [primary_turn_sse(), aux_text_sse()] {
            let (mut sock, _) = listener.accept().await.unwrap();
            requests.push(read_json_request(&mut sock).await);
            write_sse_response(&mut sock, &body).await;
        }
        requests
    });
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}
    handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: 7,
        system: "side question".into(),
        messages: vec![Message::user(Content::text("what changed?"))],
        target: ModelTarget {
            model: "test-model".into(),
            api_base: format!("http://{addr}"),
            api_key: "test-key".into(),
            provider_type: "anthropic-compatible".into(),
            provider: "anthropic-compatible".into(),
            config: ModelConfig::default(),
            agent: None,
        },
        request_config: RequestRuntimeConfig {
            request_audit: protocol::RequestAuditMode::Off,
            ..Default::default()
        },
        response_format: None,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        tools: Vec::new(),
        mode: protocol::AgentMode::default(),
        session_id: "sess".into(),
        stream: true,
        visible_retries: false,
        inherited: None,
        reply: protocol::AskReply::Text,
    })));
    let mut drafts_rejected = 0;
    let (message, error) = tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::EngineAskDraftRejected { id: 7 }) => drafts_rejected += 1,
                Some(EngineEvent::EngineAskResponse {
                    id: 7,
                    message,
                    error,
                }) => return (message, error),
                Some(_) => {}
                None => panic!("engine disconnected"),
            }
        }
    })
    .await
    .expect("the ask answers");

    assert!(error.is_none(), "{error:?}");
    let answer = message.unwrap().content.unwrap();
    assert_eq!(answer.text_content(), "sub-answer");
    assert_eq!(drafts_rejected, 1);
    let requests = server.await.unwrap();
    let denial = &requests[1]["messages"][2]["content"][0];
    assert_eq!(denial["type"], "tool_result");
    assert!(
        denial.to_string().contains("Tool use is not allowed"),
        "{denial}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_summary_survives_turn_cancel_until_explicitly_invalidated() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release = Arc::new(Semaphore::new(0));
    let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel();
    let server_release = release.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let release = server_release.clone();
            let received = received_tx.clone();
            tokio::spawn(async move {
                let _ = read_json_request(&mut sock).await;
                let _ = received.send(());
                let _permit = release.acquire().await.unwrap();
                // The cancelled ask's connection is gone by now.
                let body = aux_text_sse();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(format!("{header}{body}").as_bytes()).await;
            });
        }
    });
    let config = EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock));
    let mut handle = engine::start(config, Box::new(smelt_kernel::NoTools));
    while !matches!(handle.recv().await, Some(EngineEvent::Ready)) {}
    let ask = |id, ahead| {
        UiCommand::EngineAsk(Box::new(protocol::AskTask {
            id,
            system: "summarize".into(),
            messages: vec![
                Message::user(Content::text("history")),
                Message::user(Content::text("recent")),
            ],
            target: ModelTarget {
                model: "test-model".into(),
                api_base: format!("http://{addr}"),
                api_key: "test-key".into(),
                provider_type: "anthropic-compatible".into(),
                provider: "anthropic-compatible".into(),
                config: ModelConfig::default(),
                agent: None,
            },
            request_config: RequestRuntimeConfig {
                request_audit: protocol::RequestAuditMode::Off,
                ..Default::default()
            },
            response_format: None,
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            tools: Vec::new(),
            mode: protocol::AgentMode::default(),
            session_id: "sess".into(),
            stream: true,
            visible_retries: false,
            inherited: None,
            reply: protocol::AskReply::Summary {
                keep_recent: 1,
                prompt: Default::default(),
                ahead,
            },
        }))
    };
    handle.send(ask(3, true));
    tokio::time::timeout(TEST_DEADLINE, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    handle.send(UiCommand::CancelAsk { id: 3 });
    tokio::time::timeout(TEST_DEADLINE, async {
        while let Some(event) = handle.recv().await {
            if let EngineEvent::EngineAskResponse { id: 3, error, .. } = event {
                assert_eq!(error.unwrap().kind, protocol::ModelErrorKind::Cancelled);
                return;
            }
        }
        panic!("engine disconnected");
    })
    .await
    .expect("history invalidation stops the summary");
    handle.send(ask(1, true));
    handle.send(UiCommand::CancelAsk { id: 3 });
    handle.send(ask(2, false));
    for _ in 0..2 {
        tokio::time::timeout(TEST_DEADLINE, received_rx.recv())
            .await
            .expect("both asks reach the provider");
    }
    handle.send(UiCommand::Cancel);

    let mut answers = HashMap::new();
    tokio::time::timeout(TEST_DEADLINE, async {
        while answers.len() < 2 {
            if let Some(EngineEvent::EngineAskResponse { id, message, error }) = handle.recv().await
            {
                if id == 2 {
                    release.add_permits(2);
                }
                answers.insert(id, (message, error));
            }
        }
    })
    .await
    .expect("both asks answer");

    let (message, error) = &answers[&2];
    assert!(message.is_none());
    assert_eq!(
        error.as_ref().map(|error| error.kind),
        Some(protocol::ModelErrorKind::Cancelled)
    );
    let (message, error) = &answers[&1];
    assert!(error.is_none(), "{error:?}");
    assert_eq!(
        message
            .as_ref()
            .and_then(|m| m.content.as_ref())
            .map(|c| c.as_text().to_string()),
        Some("sub-answer".to_string())
    );
}
