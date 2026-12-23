//! Drives whole turns and asks through the public API against a scripted provider.

use protocol::clock::RealClock;
use protocol::{
    Content, HistoryItem, ModelConfig, ModelTarget, StartTurnInput, SteerId, ToolExecutionMode,
    ToolOutcome, TurnEvent,
};
use serde_json::{json, Value};
use smelt_kernel::BoxFuture;
use smelt_kernel::{
    AllowAll, Control, NoHooks, Services, ToolCall, ToolOutputBudget, Tools, Turn, TurnSettings,
};
use smelt_llm::{CancellationToken, ChatTransport, FunctionSchema, ProviderClient, ToolDefinition};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Notify};

/// Answers each request with the next scripted Anthropic event stream and
/// keeps the request bodies.
#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Vec<Value>>>,
    requests: Mutex<Vec<Value>>,
}

impl Script {
    fn new(replies: Vec<Vec<Value>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::default(),
        })
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

struct Transport(Arc<Script>);

impl ChatTransport for Transport {
    fn send(
        &self,
        request: reqwest::Request,
    ) -> Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>> {
        let body = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(|bytes| serde_json::from_slice(bytes).unwrap())
            .unwrap_or(Value::Null);
        self.0.requests.lock().unwrap().push(body);
        let events = self
            .0
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted reply for every request");
        let response = match events.as_slice() {
            [Value::String(error)] => http::Response::builder()
                .status(400)
                .body(reqwest::Body::from(error.clone())),
            [message] if message["type"] == "message" => http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(reqwest::Body::from(message.to_string())),
            events => http::Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(reqwest::Body::from(
                    events
                        .iter()
                        .map(|event| format!("data: {event}\n\n"))
                        .collect::<String>(),
                )),
        }
        .unwrap();
        Box::pin(async move { Ok(reqwest::Response::from(response)) })
    }
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {
        "id": "msg", "type": "message", "role": "assistant", "content": [], "model": "m",
        "stop_reason": null, "usage": {"input_tokens": 5, "output_tokens": 1}}})
}

fn text_reply(text: &str) -> Vec<Value> {
    vec![
        message_start(),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ]
}

/// A whole answer, for a request that does not stream.
fn message_reply(text: &str) -> Vec<Value> {
    vec![json!({
        "id": "msg", "type": "message", "role": "assistant", "model": "m",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 5, "output_tokens": 3}})]
}

/// A request the provider rejects with `body`.
fn error_reply(body: &str) -> Vec<Value> {
    vec![Value::String(body.into())]
}

fn tool_reply(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        message_start(),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": args.to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 12}}),
        json!({"type": "message_stop"}),
    ]
}

fn model() -> ModelTarget {
    ModelTarget {
        model: "m".into(),
        api_base: "http://scripted.invalid".into(),
        api_key: "k".into(),
        provider_type: "anthropic-compatible".into(),
        provider: "scripted".into(),
        config: ModelConfig::default(),
        agent: None,
    }
}

fn client(script: &Arc<Script>) -> ProviderClient {
    ProviderClient::new(smelt_llm::http_client())
        .with_transport(Some(Arc::new(Transport(Arc::clone(script)))))
}

fn settings() -> TurnSettings {
    TurnSettings {
        system_prompt: "You are a test.".into(),
        ..TurnSettings::new(model())
    }
}

fn turn(prompt: &str) -> Turn {
    Turn::new(settings(), prompt)
}

/// A `read_file` tool that answers with the path it was asked for. When
/// gated, a call reports that it started and waits to be released.
struct ReadFile {
    execution: ToolExecutionMode,
    started: Arc<Notify>,
    release: Arc<Notify>,
    /// The cancel token of each call.
    cancels: Mutex<Vec<CancellationToken>>,
}

impl ReadFile {
    fn new(execution: ToolExecutionMode) -> Self {
        Self {
            execution,
            started: Arc::default(),
            release: Arc::default(),
            cancels: Mutex::default(),
        }
    }
}

impl Tools for ReadFile {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition::new(FunctionSchema {
            name: "read_file".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        })]
    }

    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        (name == "read_file").then_some(self.execution)
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, smelt_kernel::ToolResult> {
        self.cancels
            .lock()
            .unwrap()
            .push(call.context.cancel.clone());
        Box::pin(async move {
            if matches!(self.execution, ToolExecutionMode::Sequential) {
                self.started.notify_one();
                self.release.notified().await;
            }
            let path = call.args["path"].as_str().unwrap_or_default();
            call.output.line(format!("reading {path}"));
            ToolOutcome::ok(format!("contents of {path}")).into()
        })
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<TurnEvent>>);

impl Recorder {
    fn record(&self, event: TurnEvent) {
        self.0.lock().unwrap().push(event);
    }

    /// The tool and turn milestones, in order.
    fn milestones(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                TurnEvent::ToolStarted { tool_name, .. } => Some(format!("started {tool_name}")),
                TurnEvent::ToolOutput { line, .. } => Some(format!("output {line}")),
                TurnEvent::ToolFinished { result, .. } => {
                    Some(format!("finished {}", result.content))
                }
                TurnEvent::Steered { ids, .. } => Some(format!("steered {ids:?}")),
                TurnEvent::TextDelta { delta } => Some(format!("text {delta}")),
                TurnEvent::TurnComplete { .. } => Some("complete".into()),
                TurnEvent::TurnError { message, .. } => Some(format!("error {message}")),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn tool_call_result_reaches_the_model_and_the_history() {
    let script = Script::new(vec![
        tool_reply("call-1", "read_file", json!({"path": "a.txt"})),
        text_reply("done"),
    ]);
    let tools = ReadFile::new(ToolExecutionMode::Concurrent);
    let recorder = Recorder::default();
    let events = |event| recorder.record(event);
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &tools,
        policy: &AllowAll,
        hooks: &NoHooks,
        events: &events,
    };
    let (_controls_tx, mut controls) = mpsc::unbounded_channel();

    let outcome = smelt_kernel::run(turn("read a.txt"), services, &mut controls).await;

    outcome.result.as_ref().unwrap();
    assert_eq!(outcome.stats.tools_started, 1);
    assert_eq!(
        recorder.milestones(),
        [
            "started read_file",
            "output reading a.txt",
            "finished contents of a.txt",
            "text done",
            "complete"
        ]
    );
    let [HistoryItem::User { .. }, HistoryItem::Assistant(call), HistoryItem::Assistant(answer)] =
        outcome.history.as_slice()
    else {
        panic!("unexpected history: {:?}", outcome.history);
    };
    assert_eq!(call.invocations.len(), 1);
    assert_eq!(call.invocations[0].call_id, "call-1");
    assert_eq!(call.invocations[0].result.content, "contents of a.txt");
    assert!(answer.invocations.is_empty());

    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let second = requests[1].to_string();
    assert!(second.contains("tool_result"), "{second}");
    assert!(second.contains("contents of a.txt"), "{second}");
}

#[tokio::test]
async fn the_model_sees_tool_output_within_the_turn_budget() {
    let script = Script::new(vec![
        tool_reply("call-1", "read_file", json!({"path": "a.txt"})),
        text_reply("done"),
    ]);
    let tools = ReadFile::new(ToolExecutionMode::Concurrent);
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &tools,
        policy: &AllowAll,
        hooks: &NoHooks,
        events: &|_| {},
    };
    let (_controls_tx, mut controls) = mpsc::unbounded_channel();
    let mut turn = turn("read a.txt");
    turn.settings.tool_output = ToolOutputBudget {
        tokens: 2,
        ..ToolOutputBudget::default()
    };

    let outcome = smelt_kernel::run(turn, services, &mut controls).await;

    let HistoryItem::Assistant(call) = &outcome.history[1] else {
        panic!("unexpected history: {:?}", outcome.history);
    };
    assert_eq!(call.invocations[0].result.content, "contents");
    let second = script.requests()[1].to_string();
    assert!(!second.contains("contents of a.txt"), "{second}");
}

#[tokio::test]
async fn steer_during_a_sequential_tool_follows_its_result() {
    let script = Script::new(vec![
        tool_reply("call-1", "read_file", json!({"path": "a.txt"})),
        text_reply("done"),
    ]);
    let tools = ReadFile::new(ToolExecutionMode::Sequential);
    let recorder = Recorder::default();
    let events = |event| recorder.record(event);
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &tools,
        policy: &AllowAll,
        hooks: &NoHooks,
        events: &events,
    };
    let (controls_tx, mut controls) = mpsc::unbounded_channel();

    let host = async {
        tools.started.notified().await;
        controls_tx
            .send(Control::Steer {
                id: SteerId::new(7),
                input: StartTurnInput::user(Content::text("also check b.txt")),
            })
            .unwrap();
        tokio::task::yield_now().await;
        tools.release.notify_one();
    };
    let (outcome, ()) = tokio::join!(
        smelt_kernel::run(turn("read a.txt"), services, &mut controls),
        host
    );

    outcome.result.as_ref().unwrap();
    assert_eq!(
        recorder.milestones(),
        [
            "started read_file",
            "output reading a.txt",
            "finished contents of a.txt",
            "steered [SteerId(7)]",
            "text done",
            "complete"
        ]
    );
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let second = requests[1].to_string();
    let result_at = second.find("contents of a.txt").expect("tool result sent");
    let steer_at = second.find("also check b.txt").expect("steer sent");
    assert!(result_at < steer_at, "{second}");
}

#[tokio::test]
async fn cancelling_the_turn_cancels_its_running_call() {
    let script = Script::new(vec![tool_reply(
        "call-1",
        "read_file",
        json!({"path": "a.txt"}),
    )]);
    let tools = ReadFile::new(ToolExecutionMode::Sequential);
    let recorder = Recorder::default();
    let events = |event| recorder.record(event);
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &tools,
        policy: &AllowAll,
        hooks: &NoHooks,
        events: &events,
    };
    let (controls_tx, mut controls) = mpsc::unbounded_channel();

    let host = async {
        tools.started.notified().await;
        controls_tx.send(Control::Cancel).unwrap();
    };
    tokio::join!(
        smelt_kernel::run(turn("read a.txt"), services, &mut controls),
        host
    );

    assert_eq!(
        recorder.milestones(),
        ["started read_file", "finished cancelled", "complete"]
    );
    let cancels = tools.cancels.lock().unwrap();
    assert_eq!(cancels.len(), 1);
    assert!(cancels[0].is_cancelled());
}

#[tokio::test]
async fn controlled_turn_steers_and_withdraws_before_the_next_request() {
    let script = Script::new(vec![
        tool_reply("i", "read_file", json!({"path":"a"})),
        text_reply("done"),
    ]);
    let tool = ReadFile::new(ToolExecutionMode::Sequential);
    let (started, release) = (tool.started.clone(), tool.release.clone());
    let agent = smelt_sdk::Client::from(client(&script))
        .agent(&model())
        .tools(tool);
    let mut withdrawn = vec![];
    let (turn, handle) = agent
        .turn("read")
        .turn_id(12)
        .on_event(|event| {
            if let TurnEvent::Withdrawn { ids, .. } = event {
                withdrawn.extend_from_slice(ids);
            }
        })
        .controlled();
    let (outcome, ()) = tokio::join!(turn, async {
        started.notified().await;
        assert_eq!(handle.id(), 12);
        assert!(handle.steer(SteerId::new(1), "keep this"));
        assert!(handle.steer(SteerId::new(2), "withdraw this"));
        assert!(handle.withdraw(vec![SteerId::new(2)]));
        release.notify_one();
    });
    assert!(!handle.cancel());
    assert_eq!(outcome.final_text().unwrap(), "done");
    assert_eq!(withdrawn, [SteerId::new(2)]);
    let second = script.requests()[1].to_string();
    assert!(second.contains("keep this") && !second.contains("withdraw this"));
}

#[tokio::test]
async fn session_receipts_and_side_questions_are_bound_to_their_own_turns() {
    let script = Script::new(vec![
        text_reply("one"),
        tool_reply("i", "read_file", json!({"path":"a"})),
        message_reply("private"),
        text_reply("three"),
        text_reply("four"),
    ]);
    let tool = ReadFile::new(ToolExecutionMode::Sequential);
    let started = tool.started.clone();
    let (session, driver) = smelt_sdk::Client::from(client(&script))
        .agent(&model())
        .tools(tool)
        .session();
    let task = tokio::spawn(driver);
    drop(session.submit("first").await.unwrap());
    let second = session.submit("second").await.unwrap();
    started.notified().await;
    let active = session.active().unwrap();
    assert_eq!(active.id(), 2);
    let saved = session.snapshot();
    assert_eq!(saved.turns, active.id());
    assert_eq!(saved.history, session.last().unwrap().history);
    assert!(
        matches!(second.state(), smelt_sdk::SubmissionState::Running(turn) if turn.id() == active.id())
    );
    let withdrawn = session.submit("never sent").await.unwrap();
    assert!(withdrawn.clone().cancel());
    assert!(matches!(
        withdrawn.wait().await,
        Err(smelt_sdk::WaitError::Withdrawn)
    ));
    let other = session.clone();
    let (third, aside) = tokio::join!(other.submit("third"), session.ask("private question"));
    assert_eq!(aside.unwrap(), "private");
    let fourth = session.submit("fourth").await.unwrap();
    drop(other);
    drop(session);
    assert!(second.cancel());
    let last = task.await.unwrap().unwrap();
    assert!(!withdrawn.cancel());
    assert!(!second.cancel());
    assert!(Arc::ptr_eq(
        &second.wait().await.unwrap(),
        &second.wait().await.unwrap()
    ));
    assert!(Arc::ptr_eq(&last, &fourth.wait().await.unwrap()));
    assert_eq!(
        third.unwrap().wait().await.unwrap().final_text().unwrap(),
        "three"
    );
    let cancelled = second.wait().await.unwrap();
    assert!(matches!(
        cancelled.result,
        Err(smelt_sdk::TurnError::Interrupted)
    ));
    assert_eq!(cancelled.stats.tools_started, 1);
    assert!(!active.cancel());
    assert_eq!(last.final_text().unwrap(), "four");
    let requests = script.requests();
    let side = requests[2]["messages"].to_string();
    assert!(side.contains("one") && !side.contains("second"));
    assert!(requests[2].get("tools").is_none());
    assert!(!request_text(&requests[3]).contains("private"));
    assert!(request_text(&requests[4]).contains("three"));
}

#[tokio::test]
async fn saved_history_and_turn_numbers_move_between_conversations_and_sessions() {
    let script = Script::new(vec![
        text_reply("seed reply"),
        message_reply("private"),
        text_reply("second reply"),
        text_reply("third reply"),
    ]);
    let ids = Arc::new(Mutex::new(Vec::new()));
    let seen = ids.clone();
    let agent = Arc::new(
        smelt_sdk::Client::from(client(&script))
            .agent(&model())
            .on_event(move |ctx, _| {
                if let Some(id) = ctx.turn_id {
                    let mut ids = seen.lock().unwrap();
                    if ids.last() != Some(&id) {
                        ids.push(id);
                    }
                }
            }),
    );
    let mut chat = agent.conversation();
    chat.send("seed prompt").await;
    let mut saved = chat.snapshot();
    saved.turns = 7; // History length need not match turn count after compaction.
    let bytes = serde_json::to_vec(&saved).unwrap();
    let (session, driver) = smelt_sdk::Session::from_state(
        agent.clone(),
        "restored",
        serde_json::from_slice(&bytes).unwrap(),
    );
    assert!(session.last().is_none());
    assert_eq!(session.ask("what happened?").await.unwrap(), "private");
    let task = tokio::spawn(driver);
    session
        .submit("second prompt")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let saved = session.snapshot();
    drop(session);
    task.await.unwrap();
    assert_eq!(saved.turns, 8);
    let mut resumed = agent.conversation_from(saved);
    resumed.send("third prompt").await;
    assert_eq!(*ids.lock().unwrap(), [1, 8, 9]);
    let requests = script.requests();
    for request in &requests[1..] {
        let text = request["messages"].to_string();
        assert!(text.contains("seed reply") && !text.contains("private"));
    }
    assert!(request_text(&requests[3]).contains("second reply"));
}

#[tokio::test]
async fn sessions_sharing_an_agent_identify_turns_and_questions_independently() {
    let script = Script::new(vec![
        text_reply("one"),
        text_reply("two"),
        message_reply("aside"),
    ]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = seen.clone();
    let agent = Arc::new(
        smelt_sdk::Client::from(client(&script))
            .agent(&model())
            .on_event(move |ctx, _| {
                let key = (ctx.session_id.to_owned(), ctx.turn_id);
                let mut events = events.lock().unwrap();
                if events.last() != Some(&key) {
                    events.push(key);
                }
            }),
    );
    let (a, drive_a) = smelt_sdk::Session::new(agent.clone(), "a");
    let (b, drive_b) = smelt_sdk::Session::new(agent, "b");
    tokio::join!(drive_a, drive_b, async move {
        a.submit("first").await.unwrap().wait().await.unwrap();
        b.submit("second").await.unwrap().wait().await.unwrap();
        a.ask("follow-up").await.unwrap();
    });
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("a".into(), Some(1)),
            ("b".into(), Some(1)),
            ("a".into(), None)
        ]
    );
    assert!(!request_text(&script.requests()[2]).contains("second"));
}

#[tokio::test]
async fn a_side_question_snapshots_history_before_it_is_polled() {
    let script = Script::new(vec![
        text_reply("one"),
        text_reply("two"),
        message_reply("aside"),
    ]);
    let agent = smelt_sdk::Client::from(client(&script)).agent(&model());
    let mut chat = agent.conversation();
    chat.send("first").await;
    let question = chat.ask("what happened?");
    chat.send("second").await;
    assert_eq!(question.await.unwrap(), "aside");
    let messages = request_text(&script.requests()[2]);
    assert!(messages.contains("first") && messages.contains("what happened?"));
    assert!(!messages.contains("second"));
}

#[tokio::test]
async fn withdrawal_releases_capacity_without_polling_the_driver() {
    let script = Script::new(vec![]);
    let (session, driver) = smelt_sdk::Client::from(client(&script))
        .agent(&model())
        .session();
    let first = session.submit("withdraw").await.unwrap();
    for _ in 1..smelt_sdk::queue::MAX_QUEUED_MESSAGES {
        session.submit("pending").await.unwrap();
    }
    // Leave more callers waiting than there are slots. After withdrawal,
    // only the first one should be admitted.
    let mut blocked: std::collections::VecDeque<_> = (0..smelt_sdk::queue::MAX_QUEUED_MESSAGES + 2)
        .map(|_| Box::pin(session.submit("blocked")))
        .collect();
    for caller in &mut blocked {
        tokio::select! {
            biased;
            _ = caller => panic!("full queue admitted another input"),
            _ = std::future::ready(()) => {}
        }
    }
    assert!(first.cancel());
    let timeout = std::time::Duration::from_secs(1);
    let replacement = tokio::time::timeout(timeout, blocked.pop_front().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        first.wait().await,
        Err(smelt_sdk::WaitError::Withdrawn)
    ));
    // The last caller must wake even if the others never poll again.
    drop(driver);
    assert!(tokio::time::timeout(timeout, blocked.pop_back().unwrap())
        .await
        .unwrap()
        .is_err());
    assert!(matches!(
        replacement.wait().await,
        Err(smelt_sdk::WaitError::DriverStopped)
    ));
}

#[tokio::test]
async fn dropping_the_driver_closes_pending_receipts() {
    let script = Script::new(vec![tool_reply("i", "read_file", json!({"path":"a"}))]);
    let tool = ReadFile::new(ToolExecutionMode::Sequential);
    let started = tool.started.clone();
    let (session, driver) = smelt_sdk::Client::from(client(&script))
        .agent(&model())
        .tools(tool)
        .session();
    let task = tokio::spawn(driver);
    let running = session.submit("running").await.unwrap();
    let queued = session.submit("queued").await.unwrap();
    started.notified().await;
    task.abort();
    assert!(matches!(
        running.wait().await,
        Err(smelt_sdk::WaitError::DriverStopped)
    ));
    assert!(matches!(
        queued.wait().await,
        Err(smelt_sdk::WaitError::DriverStopped)
    ));
    assert!(session.active().is_none());
    let saved = session.snapshot();
    assert_eq!(saved.turns, 1);
    assert!(saved.history.is_empty());
    assert!(session.submit("late").await.is_err());
}

#[tokio::test]
async fn ask_offers_no_tools_to_a_model_without_tool_calling() {
    let script = Script::new(vec![text_reply("done")]);
    let mut settings = settings();
    settings.model.config.tool_calling = Some(false);
    let ask = smelt_kernel::Ask {
        tools: ReadFile::new(ToolExecutionMode::Concurrent).definitions(),
        stream: true,
        ..smelt_kernel::Ask::new(settings, vec![protocol::Message::user(Content::text("hi"))])
    };

    smelt_kernel::ask(
        ask,
        &client(&script),
        &CancellationToken::new(),
        &|_| {},
        &NoHooks,
    )
    .await
    .unwrap();

    let requests = script.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("tools").is_none(), "{}", requests[0]);
}

#[tokio::test]
async fn an_agent_compacts_when_a_turn_outgrows_the_context_window() {
    let script = Script::new(vec![
        text_reply("first answer"),
        error_reply(r#"{"error":{"message":"prompt is too long"}}"#),
        message_reply("the summary"),
        text_reply("second answer"),
    ]);
    let agent = smelt_sdk::Client::from(client(&script))
        .agent(&model())
        .budget(smelt_kernel::Budget::new().max_rounds(1))
        .compaction(smelt_kernel::Compaction::default());
    let mut agent = agent.conversation();
    agent.send("first question").await;
    let outcome = agent.send("second question").await;
    assert_eq!(outcome.stats.rounds, 1);
    assert_eq!(outcome.stats.compactions, 1);
    assert_eq!(outcome.stats.provider_attempts, 3);
    assert_eq!(outcome.usage.prompt_tokens, Some(10));

    outcome.result.as_ref().unwrap();
    let requests = script.requests();
    let summarize = request_text(&requests[2]);
    assert!(summarize.contains("first question"));
    assert!(summarize.contains(smelt_kernel::SUMMARY_TASK.lines().next().unwrap()));
    let retried = request_text(&requests[3]);
    assert!(retried.contains("the summary"));
    assert!(!retried.contains("first answer"));
    assert!(retried.contains("second question"));
    assert_eq!(agent.history().len(), 3, "summary, question, answer");
}

#[path = "turn/agent.rs"]
mod agent;

/// Every text a request carries, joined.
fn request_text(request: &Value) -> String {
    request["messages"].to_string()
}
