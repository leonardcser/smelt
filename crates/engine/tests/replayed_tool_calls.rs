//! End-to-end coverage for provider-replayed tool-call IDs.

use engine::EngineConfig;
use protocol::TurnEvent;
use protocol::{
    AgentMode, Content, EngineEvent, HistoryItem, ModelConfig, ModelTarget, ReasoningEffort,
    RequestRuntimeConfig, StartTurnPayload, UiCommand,
};
use smelt_llm::{FunctionSchema, ToolDefinition};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TOOL_NAME: &str = "counted_tool";
const TOOL_CALL_ID: &str = "replayed-call";

fn sse(events: &[&str]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(event);
        body.push_str("\n\n");
    }
    body
}

fn tool_call_sse_for(call_id: &str) -> String {
    let block_start = format!(
        r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{call_id}","name":"{TOOL_NAME}","input":{{}}}}}}"#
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

fn tool_call_sse() -> String {
    tool_call_sse_for(TOOL_CALL_ID)
}

fn terminal_sse() -> String {
    sse(&[
        r#"{"type":"message_start","message":{"id":"done","type":"message","role":"assistant","content":[],"model":"x","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}"#,
        r#"{"type":"message_stop"}"#,
    ])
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

async fn run_server<F>(
    listener: TcpListener,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    mut response_for_request: F,
) where
    F: FnMut(usize) -> String + Send + 'static,
{
    let mut request_index = 0;
    loop {
        let (mut sock, _) = match listener.accept().await {
            Ok(connection) => connection,
            Err(_) => return,
        };
        let request = read_json_request(&mut sock).await;
        requests.lock().unwrap().push(request);
        let body = response_for_request(request_index);
        request_index += 1;
        write_sse_response(&mut sock, &body).await;
    }
}

/// Answer the host's permission evaluation for a dispatcher tool.
fn allow_evaluation(handle: &engine::EngineHandle, request_id: u64) {
    handle.send(UiCommand::ToolEvaluationResponse {
        request_id,
        evaluation: protocol::ToolEvaluation::default(),
    });
}

struct CountingTools {
    executions: Arc<AtomicUsize>,
}

impl smelt_kernel::Tools for CountingTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition::new(FunctionSchema {
            name: TOOL_NAME.into(),
            description: "counts executions".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
        })]
    }

    fn execution(&self, name: &str) -> Option<protocol::ToolExecutionMode> {
        (name == TOOL_NAME).then_some(protocol::ToolExecutionMode::Concurrent)
    }

    fn call<'a>(
        &'a self,
        _call: &'a smelt_kernel::ToolCall,
    ) -> futures_util::future::BoxFuture<'a, smelt_kernel::ToolResult> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(
            protocol::ToolOutcome::ok("executed").into(),
        ))
    }
}

fn count_tool_results(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Array(values) => values.iter().map(count_tool_results).sum(),
        serde_json::Value::Object(object) => {
            usize::from(
                object.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                    && object
                        .get("tool_use_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(TOOL_CALL_ID),
            ) + object.values().map(count_tool_results).sum::<usize>()
        }
        _ => 0,
    }
}

fn committed_invocations(items: &[HistoryItem]) -> impl Iterator<Item = &protocol::ToolInvocation> {
    items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Assistant(step) => Some(step.invocations.iter()),
            _ => None,
        })
        .flatten()
}

fn count_committed_invocations(
    items: &[HistoryItem],
    matches_invocation: impl Fn(&protocol::ToolInvocation) -> bool,
) -> usize {
    committed_invocations(items)
        .filter(|&invocation| matches_invocation(invocation))
        .count()
}

#[tokio::test(flavor = "current_thread")]
async fn replayed_completed_tool_call_is_not_executed_or_committed_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(run_server(
        listener,
        Arc::clone(&requests),
        |request_index| {
            if request_index < 2 {
                tool_call_sse()
            } else {
                terminal_sse()
            }
        },
    ));
    let executions = Arc::new(AtomicUsize::new(0));

    let config = EngineConfig {
        host_callbacks: engine::HostCallbacks::Disabled,
        ..EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock))
    };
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
    let dispatcher = CountingTools {
        executions: Arc::clone(&executions),
    };
    let mut handle = engine::start(config, Box::new(dispatcher));

    loop {
        match handle.recv().await {
            Some(EngineEvent::Ready) => break,
            Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                allow_evaluation(&handle, request_id)
            }
            Some(_) => {}
            None => panic!("engine closed before Ready"),
        }
    }

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("go")),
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
        tool_visibility: protocol::ToolVisibility::Interactive,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));

    let mut turn_error = None;
    let mut committed_invocations = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })) => {
                    committed_invocations +=
                        count_committed_invocations(&delta.items, |invocation| {
                            invocation.call_id == TOOL_CALL_ID
                        });
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    turn_error = Some(message)
                }
                Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before turn completion"),
            }
        }
    })
    .await
    .expect("turn did not complete");
    server.abort();

    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(committed_invocations, 1);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(count_tool_results(&requests[0]), 0);
    assert_eq!(count_tool_results(&requests[1]), 1);
    assert!(
        turn_error
            .as_deref()
            .is_some_and(|message| message.contains(TOOL_CALL_ID)),
        "expected replay error naming {TOOL_CALL_ID}, got {turn_error:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn fresh_tool_call_rounds_continue_past_previous_checkpoint() {
    const ROUNDS: usize = 70;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(run_server(
        listener,
        Arc::clone(&requests),
        |request_index| {
            if request_index < ROUNDS {
                tool_call_sse_for(&format!("fresh-call-{request_index}"))
            } else {
                terminal_sse()
            }
        },
    ));
    let executions = Arc::new(AtomicUsize::new(0));

    let config = EngineConfig {
        host_callbacks: engine::HostCallbacks::Disabled,
        ..EngineConfig::new(PathBuf::from("/tmp"), Arc::new(protocol::clock::RealClock))
    };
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
    let dispatcher = CountingTools {
        executions: Arc::clone(&executions),
    };
    let mut handle = engine::start(config, Box::new(dispatcher));

    loop {
        match handle.recv().await {
            Some(EngineEvent::Ready) => break,
            Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                allow_evaluation(&handle, request_id)
            }
            Some(_) => {}
            None => panic!("engine closed before Ready"),
        }
    }

    handle.send(UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: 1,
        input: protocol::StartTurnInput::user(Content::text("go")),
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
        tool_visibility: protocol::ToolVisibility::Interactive,
        system_prompt: "test system".into(),
        tools: Vec::new(),
    })));

    let mut turn_error = None;
    let mut committed_invocations = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match handle.recv().await {
                Some(EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })) => {
                    committed_invocations += count_committed_invocations(&delta.items, |_| true);
                }
                Some(EngineEvent::Turn(TurnEvent::TurnError { message, .. })) => {
                    turn_error = Some(message)
                }
                Some(EngineEvent::Turn(TurnEvent::TurnComplete { .. })) => break,
                Some(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                    allow_evaluation(&handle, request_id)
                }
                Some(_) => {}
                None => panic!("engine stopped before turn completion"),
            }
        }
    })
    .await
    .expect("turn did not complete");
    server.abort();

    assert_eq!(turn_error, None);
    assert_eq!(executions.load(Ordering::SeqCst), ROUNDS);
    assert_eq!(committed_invocations, ROUNDS);
    assert_eq!(requests.lock().unwrap().len(), ROUNDS + 1);
}
