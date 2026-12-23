use super::*;
use crate::external::NativeToolCall;
use crate::{EngineConfig, EngineOutput, HostCall};
use protocol::Decision;
use protocol::TurnEvent;
use protocol::{ModelTarget, ReasoningEffort};
use serial_test::serial;
use std::sync::Arc;

const FIXTURE: &str = include_str!("../../../../tests/fixtures/acp_agent.py");

struct Fixture {
    root: tempfile::TempDir,
    previous_cache: Option<std::ffi::OsString>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("agent.py"), FIXTURE).unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", root.path().join("cache"));
        Self {
            root,
            previous_cache,
        }
    }

    fn handle(&self) -> crate::EngineHandle {
        let config = EngineConfig::new(
            self.root.path().into(),
            Arc::new(protocol::clock::RealClock),
        );
        crate::start(config, Box::new(smelt_kernel::NoTools))
    }

    /// Starts turn `turn` on the agent of `scenario`, holding `history`.
    fn turn(&self, scenario: &str, turn: u64, history: &[HistoryItem]) -> StartTurnPayload {
        let root = self.root.path();
        StartTurnPayload {
            turn_id: turn,
            input: StartTurnInput::user(Content::text(format!("turn {turn}"))),
            mode: protocol::AgentMode::read(),
            model_target: ModelTarget {
                model: "smart".into(),
                provider_type: "acp".into(),
                provider: "fixture".into(),
                api_base: String::new(),
                api_key: String::new(),
                config: Default::default(),
                agent: Some(AgentCommand {
                    program: "python3".into(),
                    args: vec![root.join("agent.py").display().to_string(), scenario.into()],
                    env: [(
                        "ACP_FIXTURE_LOG".to_owned(),
                        root.join("calls.jsonl").display().to_string(),
                    )]
                    .into(),
                }),
            },
            request_config: Default::default(),
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            control_env: Default::default(),
            history: protocol::TurnHistory::Identity(protocol::HistoryIdentity::of(history)),
            session_id: "test-session".into(),
            artifact_dir: root.join("artifacts/test-session"),
            ephemeral: false,
            system_prompt: String::new(),
            native_prompt: Default::default(),
            tool_visibility: protocol::ToolVisibility::Interactive,
            tools: Vec::new(),
        }
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.path().join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn calls_of(&self, method: &str) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|call| call["method"] == method)
            .collect()
    }

    /// smelt's answers to the agent's requests.
    fn answers(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|call| call.get("method").is_none())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        match self.previous_cache.take() {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
    }
}

async fn output(handle: &mut crate::EngineHandle) -> EngineOutput {
    let output = tokio::time::timeout(Duration::from_secs(10), handle.recv_output())
        .await
        .expect("engine output timed out")
        .expect("engine disconnected");
    match output {
        EngineOutput::Event(EngineEvent::NativeSessionEvent { event, .. }) => {
            EngineOutput::Event(*event)
        }
        output => output,
    }
}

fn allow() -> ToolEvaluation {
    ToolEvaluation {
        decision: Decision::Allow,
        metadata: Default::default(),
    }
}

/// Runs the turn to its end, deciding the agent's permission requests with
/// `decide` and showing each output to `on`. Returns whether it was interrupted.
async fn run(
    handle: &mut crate::EngineHandle,
    history: &mut Vec<HistoryItem>,
    mut decide: impl FnMut(&NativeToolCall) -> Decision,
    mut on: impl FnMut(&mut crate::EngineHandle, &EngineOutput),
) -> bool {
    loop {
        let output = output(handle).await;
        on(handle, &output);
        match output {
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { call, reply, .. }) => {
                let _ = reply.send(ToolEvaluation {
                    decision: decide(&call),
                    metadata: Default::default(),
                });
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                assert_eq!(delta.first_index, history.len());
                history.extend(delta.items);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                meta,
                ..
            })) => return meta.unwrap().interrupted,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            EngineOutput::HostCall(HostCall::ModelHistory {
                identity, reply, ..
            }) => {
                let items = history[..identity.len].to_vec();
                let _ = reply.send(Ok(protocol::ModelHistorySource::items(items)));
            }
            _ => {}
        }
    }
}

/// Runs the turn to its end, allowing every call.
async fn finish(
    handle: &mut crate::EngineHandle,
    history: &mut Vec<HistoryItem>,
    on: impl FnMut(&mut crate::EngineHandle, &EngineOutput),
) -> bool {
    run(handle, history, |_| Decision::Allow, on).await
}

/// Ends the agent's session and waits until its process is gone.
async fn end_session(mut handle: crate::EngineHandle) {
    handle.send(UiCommand::EndNativeSession);
    loop {
        if let EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. }) =
            output(&mut handle).await
        {
            return;
        }
    }
}

fn text(history: &[HistoryItem]) -> String {
    serde_json::to_string(history).unwrap()
}

#[tokio::test]
#[serial(acp)]
async fn a_turn_streams_the_answer_and_smelt_policy_decides_permissions() {
    let fixture = Fixture::new();
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 1, &history),
    )));
    let mut checked = Vec::new();
    let decide = |call: &NativeToolCall| {
        checked.push((
            call.agent,
            call.tool.clone(),
            call.checked_as.clone(),
            call.access,
        ));
        Decision::Allow
    };
    let interrupted = run(&mut handle, &mut history, decide, |_, _| {}).await;
    assert!(!interrupted);
    assert_eq!(
        checked,
        [(
            AgentKind::Acp,
            "execute".to_owned(),
            Some((
                "bash".into(),
                HashMap::from([("command".into(), json!("ls"))])
            )),
            Some(protocol::Access::Full),
        )]
    );
    assert_eq!(history.len(), 3, "{}", text(&history));
    let transcript = text(&history);
    for expected in ["turn 1", "thinking", "notes", "a.txt", "Done with smart."] {
        assert!(transcript.contains(expected), "{expected} in {transcript}");
    }
    let settings = fixture.calls_of("session/set_config_option");
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0]["params"]["value"], "smart");
    let answers = fixture.answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(
        answers[0]["result"]["outcome"],
        json!({"outcome":"selected", "optionId":"yes"})
    );
    let models = cached_models("fixture");
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["fast", "smart"]
    );
}

#[tokio::test]
#[serial(acp)]
async fn a_call_smelt_policy_asks_about_runs_as_the_user_decides() {
    let fixture = Fixture::new();
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 1, &history),
    )));
    let mut asked = None;
    let decide = |call: &NativeToolCall| match call.tool.as_str() {
        "execute" => Decision::Ask,
        _ => Decision::Allow,
    };
    run(&mut handle, &mut history, decide, |handle, output| {
        if let EngineOutput::Event(EngineEvent::RequestPermission {
            request_id, native, ..
        }) = output
        {
            asked = native.clone();
            handle.send(UiCommand::PermissionDecision {
                request_id: *request_id,
                approved: false,
                message: None,
            });
        }
    })
    .await;
    assert_eq!(
        asked,
        Some(protocol::NativeTool {
            origin: "acp".into(),
            name: "execute".into()
        })
    );
    assert!(text(&history).contains("rejected"));
    assert_eq!(fixture.answers()[0]["result"]["outcome"]["optionId"], "no");
}

#[tokio::test]
#[serial(acp)]
async fn cancelling_the_turn_withdraws_the_approval_it_waits_for() {
    let fixture = Fixture::new();
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 1, &history),
    )));
    let (mut asked, mut withdrawn) = (None, None);
    let interrupted = run(
        &mut handle,
        &mut history,
        |_| Decision::Ask,
        |handle, output| match output {
            EngineOutput::Event(EngineEvent::RequestPermission { invocation_id, .. }) => {
                asked = Some(*invocation_id);
                handle.send(UiCommand::Cancel);
            }
            EngineOutput::Event(EngineEvent::ToolExecutionCancelled { invocation_id, .. }) => {
                withdrawn = Some(*invocation_id);
            }
            _ => {}
        },
    )
    .await;
    assert!(interrupted);
    assert!(asked.is_some());
    assert_eq!(withdrawn, asked);
}

#[tokio::test]
#[serial(acp)]
async fn a_new_process_resumes_the_linked_session() {
    let fixture = Fixture::new();
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 1, &history),
    )));
    finish(&mut handle, &mut history, |_, _| {}).await;
    end_session(handle).await;

    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 2, &history),
    )));
    finish(&mut handle, &mut history, |_, _| {}).await;
    let loads = fixture.calls_of("session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], "session-1");
    assert_eq!(fixture.calls_of("session/new").len(), 1);
    let prompts = fixture.calls_of("session/prompt");
    assert_eq!(
        prompts[1]["params"]["prompt"],
        json!([{"type":"text", "text":"turn 2"}])
    );
}

#[tokio::test]
#[serial(acp)]
async fn a_new_session_imports_the_history() {
    let fixture = Fixture::new();
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 1, &history),
    )));
    finish(&mut handle, &mut history, |_, _| {}).await;
    end_session(handle).await;
    std::fs::remove_file(
        fixture
            .root
            .path()
            .join("artifacts/test-session/acp-session.json"),
    )
    .unwrap();

    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("text", 2, &history),
    )));
    finish(&mut handle, &mut history, |_, _| {}).await;
    assert_eq!(fixture.calls_of("session/new").len(), 2);
    let prompts = fixture.calls_of("session/prompt");
    let prompt = &prompts[1]["params"]["prompt"];
    assert!(prompt[0]["text"]
        .as_str()
        .unwrap()
        .contains("Done with smart."));
    assert_eq!(prompt[1]["text"], "turn 2");
}

#[tokio::test]
#[serial(acp)]
async fn cancel_ends_the_turn_and_the_next_turn_gets_none_of_the_cancelled_answer() {
    let fixture = Fixture::new();
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("hang", 1, &history),
    )));
    let interrupted = finish(&mut handle, &mut history, |handle, output| {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TextDelta { delta })) =
            output
        {
            assert_eq!(delta, "working");
            handle.send(UiCommand::Cancel);
        }
    })
    .await;
    assert!(interrupted);

    handle.send(UiCommand::StartTurn(Box::new(
        fixture.turn("hang", 2, &history),
    )));
    let interrupted = finish(&mut handle, &mut history, |_, output| {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TextDelta { delta })) =
            output
        {
            assert_ne!(delta, "LATE");
        }
    })
    .await;
    assert!(!interrupted);
    assert!(!text(&history).contains("LATE"));
    assert_eq!(fixture.calls_of("initialize").len(), 1);
    assert_eq!(fixture.calls_of("session/cancel").len(), 1);
}

#[tokio::test]
#[serial(acp)]
async fn an_agent_that_needs_a_login_says_how_to_sign_in() {
    let fixture = Fixture::new();
    let mut handle = fixture.handle();
    handle.send(UiCommand::StartTurn(Box::new(fixture.turn("auth", 1, &[]))));
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => {
                assert!(message.contains("sign in"), "{message}");
                assert!(message.contains("Google (run fixture login)"), "{message}");
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => panic!("turn completed"),
            _ => {}
        }
    }
}

#[tokio::test]
#[serial(acp)]
async fn the_agent_calls_smelt_tools_through_mcp() {
    let fixture = Fixture::new();
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    let mut turn = fixture.turn("mcp", 1, &history);
    turn.tools.push(
        serde_json::from_value(json!({
            "name": "echo", "description": "Echoes", "parameters": {"type": "object"}
        }))
        .unwrap(),
    );
    handle.send(UiCommand::StartTurn(Box::new(turn)));
    finish(&mut handle, &mut history, |handle, output| match output {
        EngineOutput::Event(EngineEvent::ToolEvaluationRequest {
            request_id,
            tool_name,
            args,
            ..
        }) => {
            assert_eq!((tool_name.as_str(), &args["text"]), ("echo", &json!("hi")));
            handle.send(UiCommand::ToolEvaluationResponse {
                request_id: *request_id,
                evaluation: allow(),
            });
        }
        EngineOutput::Event(EngineEvent::ToolDispatch {
            request_id,
            invocation_id,
            call_id,
            ..
        }) => handle.send(UiCommand::ToolResult {
            request_id: *request_id,
            invocation_id: *invocation_id,
            call_id: call_id.clone(),
            outcome: protocol::ToolOutcome::ok("hi back"),
        }),
        _ => {}
    })
    .await;
    assert!(
        text(&history).contains("tools echo -> hi back"),
        "{}",
        text(&history)
    );
}

#[test]
fn prompts_carry_text_and_image_blocks() {
    let content = Content::Parts(vec![
        protocol::ContentPart::Text {
            text: "look".into(),
        },
        protocol::ContentPart::ImageUrl {
            url: "data:image/png;base64,AAAA".into(),
            label: None,
        },
    ]);
    assert_eq!(
        user_content(&content).ok().unwrap(),
        vec![
            json!({"type":"text", "text":"look"}),
            json!({"type":"image", "mimeType":"image/png", "data":"AAAA"}),
        ]
    );
}
