use super::*;
use crate::{EngineConfig, EngineOutput, HostCall};
use protocol::TurnEvent;
use protocol::{ModelTarget, ReasoningEffort};
use serial_test::serial;
use std::path::Path;
use std::sync::Arc;

struct Fixture {
    root: tempfile::TempDir,
    previous_executable: Option<std::ffi::OsString>,
    previous_scenario: Option<std::ffi::OsString>,
    previous_log: Option<std::ffi::OsString>,
    previous_cache: Option<std::ffi::OsString>,
    previous_config: Option<std::ffi::OsString>,
}

impl Fixture {
    fn new(scenario: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("claude");
        std::fs::write(
            &executable,
            include_str!("../../../../tests/fixtures/claude_code.py"),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self {
            root,
            previous_executable: std::env::var_os("SMELT_CLAUDE_CODE_EXECUTABLE"),
            previous_scenario: std::env::var_os("SMELT_CLAUDE_FIXTURE"),
            previous_log: std::env::var_os("SMELT_CLAUDE_FIXTURE_LOG"),
            previous_cache: std::env::var_os("XDG_CACHE_HOME"),
            previous_config: std::env::var_os("CLAUDE_CONFIG_DIR"),
        };
        std::env::set_var("SMELT_CLAUDE_CODE_EXECUTABLE", executable);
        std::env::set_var("SMELT_CLAUDE_FIXTURE", scenario);
        std::env::set_var(
            "SMELT_CLAUDE_FIXTURE_LOG",
            fixture.root.path().join("calls.jsonl"),
        );
        std::env::set_var("XDG_CACHE_HOME", fixture.root.path().join("cache"));
        // No stored login, so nothing reaches Anthropic's API.
        std::env::set_var("CLAUDE_CONFIG_DIR", fixture.root.path().join("config"));
        fixture
    }

    fn handle(&self) -> crate::EngineHandle {
        let config = EngineConfig::new(
            self.root.path().into(),
            Arc::new(protocol::clock::RealClock),
        );
        crate::start(config, Box::new(smelt_kernel::NoTools))
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.path().join("calls.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Waits for Claude Code to log a call that matches, which it does on its own time.
    async fn wait_for(&self, expected: &str, matches: impl Fn(&Value) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.calls().iter().any(&matches) {
            assert!(std::time::Instant::now() < deadline, "{expected}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for (key, value) in [
            (
                "SMELT_CLAUDE_CODE_EXECUTABLE",
                self.previous_executable.take(),
            ),
            ("SMELT_CLAUDE_FIXTURE", self.previous_scenario.take()),
            ("SMELT_CLAUDE_FIXTURE_LOG", self.previous_log.take()),
            ("XDG_CACHE_HOME", self.previous_cache.take()),
            ("CLAUDE_CONFIG_DIR", self.previous_config.take()),
        ] {
            if let Some(value) = value {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
    }
}

fn identity(history: &[HistoryItem]) -> protocol::HistoryIdentity {
    protocol::HistoryIdentity::of(history)
}

/// Starts a turn as smelt does for Claude Code: by the identity of `history`.
fn payload(root: &Path, turn: u64, history: Vec<HistoryItem>) -> UiCommand {
    UiCommand::StartTurn(Box::new(StartTurnPayload {
        turn_id: turn,
        input: StartTurnInput::user(Content::text(format!("turn {turn}"))),
        mode: protocol::AgentMode::read(),
        model_target: ModelTarget {
            model: "sonnet".into(),
            provider_type: "claude-code".into(),
            provider: "claude-code".into(),
            api_base: String::new(),
            api_key: String::new(),
            config: Default::default(),
            agent: None,
        },
        request_config: Default::default(),
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        control_env: Default::default(),
        history: protocol::TurnHistory::Identity(identity(&history)),
        session_id: "test-session".into(),
        artifact_dir: root.join("artifacts/test-session"),
        ephemeral: false,
        system_prompt: String::new(),
        native_prompt: Default::default(),
        audience: protocol::Audience::INTERACTIVE,
        tools: Vec::new(),
    }))
}

async fn output(handle: &mut crate::EngineHandle) -> EngineOutput {
    let output = tokio::time::timeout(Duration::from_secs(8), handle.recv_output())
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

/// The answers a turn gave its steers.
#[derive(Debug, Default, PartialEq)]
struct SteerAnswers {
    steered: Vec<protocol::SteerId>,
    withdrawn: Vec<protocol::SteerId>,
}

async fn finish(
    handle: &mut crate::EngineHandle,
    history: &mut Vec<HistoryItem>,
) -> protocol::TurnMeta {
    finish_steering(handle, history, &mut SteerAnswers::default()).await
}

async fn finish_steering(
    handle: &mut crate::EngineHandle,
    history: &mut Vec<HistoryItem>,
    answers: &mut SteerAnswers,
) -> protocol::TurnMeta {
    loop {
        match output(handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                assert_eq!(delta.first_index, history.len());
                history.extend(delta.items);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::Steered {
                ids,
                delta,
                ..
            })) => {
                assert_eq!(delta.first_index, history.len());
                history.extend(delta.items);
                answers.steered.extend(ids);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::Withdrawn {
                ids, ..
            })) => {
                answers.withdrawn.extend(ids);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                meta,
                ..
            })) => return meta.unwrap(),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            EngineOutput::HostCall(crate::HostCall::NativeToolEvaluation { reply, .. }) => {
                let _ = reply.send(ToolEvaluation {
                    decision: Decision::Allow,
                    metadata: Default::default(),
                });
            }
            EngineOutput::HostCall(crate::HostCall::ModelHistory {
                identity, reply, ..
            }) => {
                let items = history[..identity.len].to_vec();
                assert_eq!(self::identity(&items), identity);
                let _ = reply.send(Ok(protocol::ModelHistorySource::items(items)));
            }
            _ => {}
        }
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn stopping_one_native_child_preserves_sibling_and_parent() {
    let fixture = Fixture::new("subagent-stop");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut refused = false;
    let mut stopped = false;
    let mut sibling_completed = false;
    let mut sibling_output = false;
    let stop = |action| UiCommand::StopAgent {
        session_id: "test-session".into(),
        agent_id: "claude-code:one".into(),
        action: protocol::ActionId::new(action),
    };
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::ActionFailed { action, error }) => {
                // The first stop is refused; the retry stops it.
                assert_eq!((action.get(), error.as_str()), (1, "busy"));
                refused = true;
                handle.send(stop(2));
            }
            EngineOutput::Event(EngineEvent::AgentUpdated { agent, .. }) => {
                if agent.id == "claude-code:two" && agent.status == protocol::AgentStatus::Running {
                    handle.send(UiCommand::StopAgent {
                        session_id: "other-session".into(),
                        agent_id: "claude-code:one".into(),
                        action: protocol::ActionId::new(1),
                    });
                    handle.send(stop(1));
                }
                stopped |= agent.id == "claude-code:one"
                    && agent.status == protocol::AgentStatus::Cancelled;
                sibling_completed |= agent.id == "claude-code:two"
                    && agent.status == protocol::AgentStatus::Completed;
            }
            EngineOutput::Event(EngineEvent::AgentOutput {
                event, agent_id, ..
            }) if agent_id == "claude-code:two" => {
                sibling_output |= matches!(event.as_ref(), protocol::EngineEvent::Turn(TurnEvent::TextDelta { delta }) if delta == "CHILD_SIBLING_REPORT");
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                assert!(!serde_json::to_string(&delta.items)
                    .unwrap()
                    .contains("CHILD_SIBLING_REPORT"));
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                let _ = reply.send(ToolEvaluation {
                    decision: Decision::Allow,
                    metadata: Default::default(),
                });
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                meta,
                ..
            })) => {
                assert!(!meta.unwrap().interrupted);
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert!(refused && stopped && sibling_completed && sibling_output);
    let calls = fixture.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["request"]["subtype"] == "stop_task")
            .count(),
        2
    );
    assert!(!calls
        .iter()
        .any(|call| call["request"]["subtype"] == "interrupt"));
}

#[tokio::test]
#[serial(claude_code)]
async fn foreground_child_isolated_transcript_and_policy_callbacks() {
    let fixture = Fixture::new("subagent-foreground");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut child_history = Vec::new();
    let mut child_read = false;
    let mut evaluated = false;
    let mut completed = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                let text = serde_json::to_string(&delta.items).unwrap();
                assert!(!text.contains("CHILD_"));
                assert!(!text.contains("child-read"));
            }
            EngineOutput::Event(EngineEvent::AgentOutput {
                agent_id, event, ..
            }) => {
                assert_eq!(agent_id, "claude-code:child-task");
                match *event {
                    protocol::EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. }) => {
                        assert_eq!(delta.first_index, child_history.len());
                        child_history.extend(delta.items);
                    }
                    protocol::EngineEvent::Turn(TurnEvent::ToolFinished {
                        result,
                        call_id,
                        ..
                    }) => {
                        assert_eq!(call_id, "child-read");
                        assert!(result.is_error);
                        assert_eq!(result.content, "CHILD_READ_DENIED");
                        child_read = true;
                    }
                    _ => {}
                }
            }
            EngineOutput::Event(EngineEvent::AgentUpdated { agent, .. }) => {
                assert_eq!(agent.owner, protocol::AgentOwner::ClaudeCode);
                completed |= agent.status == protocol::AgentStatus::Completed;
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { call, reply, .. }) => {
                evaluated |= call.tool == "Read";
                let _ = reply.send(ToolEvaluation {
                    decision: if call.tool == "Read" {
                        Decision::Deny
                    } else {
                        Decision::Allow
                    },
                    metadata: Default::default(),
                });
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert!(completed && evaluated && child_read);
    let text = serde_json::to_string(&child_history).unwrap();
    assert!(text.contains("CHILD_BEFORE_START"));
    assert!(text.contains("CHILD_READ_DENIED"));
}

#[tokio::test]
#[serial(claude_code)]
async fn a_background_child_waiting_on_smelt_leaves_the_main_agent_idle() {
    let fixture = Fixture::new("subagent-background");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut completions = 0;
    let mut working = None;
    let held = loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => completions += 1,
            EngineOutput::Event(EngineEvent::NativeSessionState { working: state, .. }) => {
                working = Some(state);
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { call, reply, .. })
                if call.tool == "Read" =>
            {
                break reply
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                let _ = reply.send(ToolEvaluation {
                    decision: Decision::Allow,
                    metadata: Default::default(),
                });
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    };
    assert_eq!(
        completions, 1,
        "the main agent answered before its child asks"
    );
    // The child's unanswered call does not make the main agent work.
    while let Ok(output) =
        tokio::time::timeout(Duration::from_millis(300), output(&mut handle)).await
    {
        match output {
            EngineOutput::Event(EngineEvent::NativeSessionState { working: state, .. }) => {
                working = Some(state);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(working, Some(false), "idle while the child waits on smelt");
    let _ = held.send(ToolEvaluation {
        decision: Decision::Deny,
        metadata: Default::default(),
    });
    // The child's report wakes the main agent once, which then goes idle.
    let mut history = Vec::new();
    let mut woke = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                history.extend(delta.items);
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { working: true, .. }) => {
                woke = true;
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { working: false, .. }) if woke => {
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    let parent = serde_json::to_string(&history).unwrap();
    assert_eq!(parent.matches("BACKGROUND_WAKE_REPLY").count(), 1);
}

#[tokio::test]
#[serial(claude_code)]
async fn background_child_outlives_parent_result_and_reports_only_its_summary_to_the_parent() {
    let fixture = Fixture::new("subagent-background");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut completions = 0;
    let mut child_completed = false;
    let mut child_history = String::new();
    let mut late_evaluation = false;
    let mut idle_beside_child = false;
    let mut history = Vec::new();
    let (mut prompt_tokens, mut completion_tokens) = (0, 0);
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                assert_eq!(delta.first_index, history.len());
                history.extend(delta.items);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => completions += 1,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TokenUsage(call))) => {
                prompt_tokens += call.usage.prompt_tokens.unwrap_or(0);
                completion_tokens += call.usage.completion_tokens.unwrap_or(0);
            }
            EngineOutput::Event(EngineEvent::AgentOutput { event, .. }) => {
                if let protocol::EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. }) =
                    *event
                {
                    child_history.push_str(&serde_json::to_string(&delta.items).unwrap());
                }
            }
            EngineOutput::Event(EngineEvent::AgentUpdated { agent, .. })
                if agent.status.is_terminal() =>
            {
                assert_eq!(agent.status, protocol::AgentStatus::Completed);
                assert_eq!(
                    completions, 1,
                    "background child must outlive root completion"
                );
                child_completed = true;
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                late_evaluation |= completions == 1;
                let _ = reply.send(ToolEvaluation {
                    decision: if completions == 1 {
                        Decision::Deny
                    } else {
                        Decision::Allow
                    },
                    metadata: Default::default(),
                });
            }
            // A running child does not hold the next prompt back; its wake does.
            EngineOutput::Event(EngineEvent::NativeSessionState { working: false, .. }) => {
                if child_completed {
                    break;
                }
                idle_beside_child = true;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(completions, 1, "parent completes exactly once");
    assert!(child_completed && late_evaluation && idle_beside_child);
    assert!(child_history.contains("CHILD_READ_DENIED"));
    assert!(child_history.contains("CHILD_REPORT_ONLY"));
    let parent = serde_json::to_string(&history).unwrap();
    assert_eq!(parent.matches("BACKGROUND_WAKE_REPLY").count(), 1);
    assert!(!parent.contains("CHILD_READ_DENIED"));
    // The child's transcript stays its own; the parent receives its summary once.
    let reports: Vec<_> = history
        .iter()
        .filter(|item| {
            serde_json::to_string(item)
                .unwrap()
                .contains("CHILD_REPORT_ONLY")
        })
        .collect();
    assert!(
        matches!(
            reports.as_slice(),
            [HistoryItem::Note(protocol::HistoryNote::Delivery {
                event: protocol::DeliveryEvent::AgentEnded {
                    status: protocol::AgentStatus::Completed,
                    ..
                },
                body,
                ..
            })] if body == "CHILD_REPORT_ONLY"
        ),
        "{reports:?}"
    );
    assert_eq!((prompt_tokens, completion_tokens), (7, 11));

    assert!(
        session::load(
            &fixture.root.path().join("artifacts/test-session"),
            fixture.root.path(),
            &identity(&history)
        )
        .is_some(),
        "the settled native session must be resumable with its wake history"
    );
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;
    let calls = fixture.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.get("argv").is_some())
            .count(),
        1,
        "the next turn continues on the same native process"
    );
    let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap();
    assert_eq!(prompt["message"]["content"][0]["text"], "turn 2");
}

#[tokio::test]
#[serial(claude_code)]
async fn the_native_process_receives_the_session_control_identity() {
    let fixture = Fixture::new("text");
    std::env::set_var(protocol::event::CONTROL_TURN_ENV, "stale-outer-turn");
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(mut turn) = payload(fixture.root.path(), 1, history.clone()) else {
        unreachable!()
    };
    turn.control_env = HashMap::from([(
        protocol::event::CONTROL_SESSION_ENV.to_string(),
        "test-session".to_string(),
    )]);
    handle.send(UiCommand::StartTurn(turn));
    finish(&mut handle, &mut history).await;
    std::env::remove_var(protocol::event::CONTROL_TURN_ENV);

    let calls = fixture.calls();
    let launch = calls
        .iter()
        .find(|call| call.get("argv").is_some())
        .unwrap();
    assert_eq!(
        launch["control"],
        json!({"SMELT_SESSION_ID": "test-session"}),
        "the outer instance's turn must not leak"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn an_interactive_turn_completes_once_claude_code_is_idle() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut working = None;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::NativeSessionState { working: now, .. }) => {
                working = Some(now);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(
        working,
        Some(false),
        "the host must see the session idle when the turn ends"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn an_empty_turn_continues_without_a_user_message_in_history() {
    let fixture = Fixture::new("text");
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;
    let before = history.len();
    let UiCommand::StartTurn(mut empty) = payload(fixture.root.path(), 2, history.clone()) else {
        unreachable!()
    };
    empty.input = StartTurnInput::user(Content::text(""));
    handle.send(UiCommand::StartTurn(empty));
    finish(&mut handle, &mut history).await;

    assert!(
        history[before..]
            .iter()
            .all(|item| !matches!(item, HistoryItem::User { .. })),
        "a continuation records no user message"
    );
    let calls = fixture.calls();
    let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap();
    assert_eq!(prompt["message"]["content"][0]["text"], "continue");
}

#[tokio::test]
#[serial(claude_code)]
async fn resumes_native_session_and_rewinds_without_replaying_tools() {
    let fixture = Fixture::new("text");
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    assert!(!finish(&mut handle, &mut history).await.interrupted);
    drop(handle);
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;
    let launches: Vec<_> = fixture
        .calls()
        .into_iter()
        .filter(|call| call.get("argv").is_some())
        .collect();
    assert!(launches[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str().is_some_and(|s| s.starts_with("--resume="))));
    history.truncate(1);
    handle.send(payload(fixture.root.path(), 3, history.clone()));
    finish(&mut handle, &mut history).await;
    let calls = fixture.calls();
    let launch = calls
        .iter()
        .rfind(|call| call.get("argv").is_some())
        .unwrap();
    assert!(!launch["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str().is_some_and(|s| s.starts_with("--resume="))));
    let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap();
    assert!(prompt["message"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("historical context"));
}

#[tokio::test]
#[serial(claude_code)]
async fn resumed_native_plan_uses_the_saved_acknowledged_write() {
    let fixture = Fixture::new("plan-save");
    let mut history = Vec::new();
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    // The turn ends once Claude Code is idle, so stopping it keeps the session.
    finish(&mut handle, &mut history).await;
    drop(handle);
    let directory = plan_directory(&fixture.root.path().join("artifacts/test-session"));
    std::fs::write(directory.join("unrelated.md"), "# Unrelated plan").unwrap();
    std::env::set_var("SMELT_CLAUDE_FIXTURE", "plan-resume");
    let mut handle = fixture.handle();
    let mut request = payload(fixture.root.path(), 2, history.clone());
    if let UiCommand::StartTurn(payload) = &mut request {
        payload.tools.push(
            serde_json::from_value(json!({
                "name":"present_plan", "description":"test adapter", "parameters":{}
            }))
            .unwrap(),
        );
    }
    handle.send(request);
    let mut presented = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::ToolEvaluationRequest {
                request_id, args, ..
            }) => {
                assert_eq!(
                    args["plan"],
                    "# Fixture plan\n\nImplement the selected fixture features."
                );
                handle.send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision: Decision::Allow,
                        metadata: Default::default(),
                    },
                });
            }
            EngineOutput::Event(EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                args,
                ..
            }) => {
                assert_eq!(
                    args["plan"],
                    "# Fixture plan\n\nImplement the selected fixture features."
                );
                presented = true;
                handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome {
                        content: "Saved draft".into(),
                        is_error: false,
                        metadata: Some(json!({"action":"draft"})),
                        display_content: Vec::new(),
                        attachments: Vec::new(),
                    },
                });
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert!(presented, "resumed plan never reached host UI adapter");
    let launches: Vec<_> = fixture
        .calls()
        .into_iter()
        .filter(|call| call.get("argv").is_some())
        .collect();
    assert!(launches[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str().is_some_and(|arg| arg.starts_with("--resume="))));
}

#[tokio::test]
#[serial(claude_code)]
async fn queued_input_is_acknowledged_and_committed_exactly_once() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(1),
        input: StartTurnInput::user(Content::text("queued")),
    });
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .count(),
        2
    );
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| call["type"] == "user")
            .count(),
        2
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn another_agents_message_joins_the_conversation_before_the_answer_to_it() {
    let fixture = Fixture::new("peer-message");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    let message = history
        .iter()
        .position(|item| {
            matches!(item, HistoryItem::Note(protocol::HistoryNote::Delivery {
                event: protocol::DeliveryEvent::AgentMessage { from },
                body,
                ..
            }) if from == "worker" && body == "PEER_BODY")
        })
        .expect("the message is in the conversation");
    let answer = history
        .iter()
        .position(|item| matches!(item, HistoryItem::Assistant(_)))
        .unwrap();
    assert!(message < answer);
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains("cross-session-message"),
        "the envelope stays out of the conversation"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn steers_reach_claude_code_mid_turn_and_follow_the_step_they_join() {
    let fixture = Fixture::new("steer");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(2),
        input: StartTurnInput::user(Content::text("steered")),
    });
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    let kinds: Vec<_> = history
        .iter()
        .map(|item| match item {
            HistoryItem::User { .. } => "user",
            HistoryItem::Assistant(step) if !step.invocations.is_empty() => "tool",
            HistoryItem::Assistant(_) => "answer",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["user", "tool", "user", "answer"]);
    let steer = fixture
        .calls()
        .into_iter()
        .find(|call| call["type"] == "user" && call["priority"] == "next")
        .expect("the steer is sent while Claude Code works");
    assert!(steer["uuid"].is_string());
}

#[tokio::test]
#[serial(claude_code)]
async fn a_mid_turn_mode_note_joins_the_conversation_as_itself_once_taken() {
    let fixture = Fixture::new("steer");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let note = protocol::HistoryNote::mode_change_for_transition("read", "write", "now in write");
    handle.send(UiCommand::AppendHistoryItem {
        append: protocol::HistoryAppend::mode_change(
            HistoryItem::note(note.clone()),
            protocol::AgentMode::read(),
        ),
    });
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    let notes: Vec<_> = history.iter().filter_map(HistoryItem::as_note).collect();
    assert_eq!(notes, [&note]);
    let sent = fixture
        .calls()
        .into_iter()
        .find(|call| call["type"] == "user" && call["priority"] == "next")
        .expect("the note is sent while Claude Code works");
    assert_eq!(
        sent["message"]["content"][0]["text"],
        note.to_model_text(),
        "Claude Code reads the note as the model does"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn a_withdrawn_steer_is_dropped_by_claude_code_and_never_committed() {
    let fixture = Fixture::new("steer-cancel");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    wait_for_tool(&fixture, &mut handle, &mut history).await;
    let id = protocol::SteerId::new(3);
    handle.send(UiCommand::Steer {
        id,
        input: StartTurnInput::user(Content::text("withdrawn")),
    });
    handle.send(UiCommand::Withdraw { ids: vec![id] });
    let mut answers = SteerAnswers::default();
    finish_steering(&mut handle, &mut history, &mut answers).await;
    assert_eq!(
        answers,
        SteerAnswers {
            steered: Vec::new(),
            withdrawn: vec![id],
        }
    );
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .count(),
        1,
        "a withdrawn steer never joins the conversation"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn a_steer_claude_code_took_before_its_withdrawal_joins_the_conversation_once() {
    let fixture = Fixture::new("steer-taken");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    wait_for_tool(&fixture, &mut handle, &mut history).await;
    let id = protocol::SteerId::new(4);
    handle.send(UiCommand::Steer {
        id,
        input: StartTurnInput::user(Content::text("taken")),
    });
    handle.send(UiCommand::Withdraw { ids: vec![id] });
    let mut answers = SteerAnswers::default();
    finish_steering(&mut handle, &mut history, &mut answers).await;
    assert_eq!(
        answers,
        SteerAnswers {
            steered: vec![id],
            withdrawn: Vec::new(),
        },
        "the host learns the steer was committed, never that it was withdrawn"
    );
    let taken = history
        .iter()
        .filter(|item| {
            matches!(item, HistoryItem::User { content, .. } if content.text_content() == "taken")
        })
        .count();
    assert_eq!(taken, 1);
}

#[tokio::test]
#[serial(claude_code)]
async fn a_steer_that_arrives_after_its_turn_never_reaches_the_next_one() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;
    handle.send(UiCommand::Steer {
        id: protocol::SteerId::new(5),
        input: StartTurnInput::user(Content::text("LATE_STEER")),
    });
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    let mut answers = SteerAnswers::default();
    finish_steering(&mut handle, &mut history, &mut answers).await;
    assert_eq!(answers, SteerAnswers::default());
    let late = fixture
        .calls()
        .into_iter()
        .filter(|call| call["type"] == "user" && call.to_string().contains("LATE_STEER"))
        .count();
    assert_eq!(late, 0, "the host takes a late steer back with its turn");
}

/// Starts a steer scenario's turn and waits until its tool runs.
async fn wait_for_tool(
    fixture: &Fixture,
    handle: &mut crate::EngineHandle,
    history: &mut Vec<HistoryItem>,
) {
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    loop {
        match output(handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                history.extend(delta.items);
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::ToolStarted { .. })) => {
                return
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn idle_native_processes_are_released_and_resumed_on_the_next_turn() {
    let fixture = Fixture::new("text");
    let mut config = EngineConfig::new(
        fixture.root.path().into(),
        Arc::new(protocol::clock::RealClock),
    );
    config.native_idle_timeout = Duration::from_millis(200);
    let mut handle = crate::start(config, Box::new(smelt_kernel::NoTools));
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;
    while !matches!(
        output(&mut handle).await,
        EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. })
    ) {}
    let pid = fixture.calls()[0]["pid"].as_u64().unwrap() as i32;
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "idle process kept running"
    );

    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;
    let launches: Vec<_> = fixture
        .calls()
        .into_iter()
        .filter(|call| call.get("argv").is_some())
        .collect();
    assert_eq!(launches.len(), 2);
    assert!(launches[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str().is_some_and(|s| s.starts_with("--resume="))));
}

#[tokio::test]
#[serial(claude_code)]
async fn cancellation_ends_the_turn_and_the_session_end_reaps_claude_code() {
    let fixture = Fixture::new("hang");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    loop {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
            delta,
            ..
        })) = output(&mut handle).await
        {
            history.extend(delta.items);
            break;
        }
    }
    handle.send(UiCommand::Cancel);
    assert!(finish(&mut handle, &mut history).await.interrupted);
    let pid = fixture.calls()[0]["pid"].as_u64().unwrap() as i32;
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "a cancelled turn ended Claude Code"
    );
    // Claude Code reads the interrupt on its own time.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !fixture
        .calls()
        .iter()
        .any(|call| call["request"]["subtype"] == "interrupt")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "no interrupt reached Claude Code"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    handle.send(UiCommand::EndNativeSession);
    while !matches!(
        output(&mut handle).await,
        EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. })
    ) {}
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "native process remained alive after the session ended"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn a_turn_after_cancellation_continues_on_the_same_process() {
    let fixture = Fixture::new("cancel-continue");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    let mut shells = Vec::new();
    while !serde_json::to_string(&history)
        .unwrap()
        .contains("KEPT_STEP")
    {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(EngineEvent::NativeProcesses { processes }) => shells = processes,
            _ => {}
        }
    }
    handle.send(UiCommand::Cancel);
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::NativeProcesses { processes }) => shells = processes,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                meta,
                ..
            })) => {
                assert!(meta.unwrap().interrupted);
                break;
            }
            _ => {}
        }
    }

    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;
    assert_eq!(shells.len(), 1, "the background shell outlives the cancel");
    assert!(!fixture
        .calls()
        .iter()
        .any(|call| call["request"]["subtype"] == "stop_task"));
    let history = serde_json::to_string(&history).unwrap();
    assert!(history.contains("KEPT_STEP"));
    assert!(history.contains("fixture answer"));
    assert!(!history.contains("LATE_FRAME") && !history.contains("LATE_RESULT"));
    let launches = fixture
        .calls()
        .iter()
        .filter(|call| call.get("argv").is_some())
        .count();
    assert_eq!(launches, 1, "the next turn relaunched Claude Code");
}

#[tokio::test]
#[serial(claude_code)]
async fn a_prompt_sent_while_claude_code_works_on_its_own_starts_once_taken() {
    let fixture = Fixture::new("monitor-wake");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    fixture
        .wait_for("Claude Code never woke", |call| call["wake"] == "started")
        .await;

    handle.send(payload(fixture.root.path(), 2, history.clone()));
    let meta = finish(&mut handle, &mut history).await;
    assert!(!meta.interrupted);
    assert!(
        fixture
            .calls()
            .iter()
            .any(|call| call["wake"] == "prompted"),
        "the prompt waited for Claude Code instead of its queue"
    );
    let history = serde_json::to_string(&history).unwrap();
    let prompt = history.find("turn 2").expect("second prompt");
    let wake = prompt
        + history[prompt..]
            .find("MONITOR_WAKE_REPLY")
            .expect("wake reply");
    assert!(
        history[wake..].contains("fixture answer"),
        "the wake reply ended the turn"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn cancelling_interrupts_claude_code_thinking_on_its_own() {
    let fixture = Fixture::new("monitor-wake");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    finish(&mut handle, &mut Vec::new()).await;
    // The engine sees the wake before the cancel.
    while !matches!(
        output(&mut handle).await,
        EngineOutput::Event(EngineEvent::NativeSessionState { working: true, .. })
    ) {}

    handle.send(UiCommand::Cancel);
    fixture
        .wait_for("no interrupt reached Claude Code", |call| {
            call["request"]["subtype"] == "interrupt"
        })
        .await;
}

#[tokio::test]
#[serial(claude_code)]
async fn cancelling_a_prompt_claude_code_has_not_taken_withdraws_it() {
    let fixture = Fixture::new("monitor-wake-held");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    fixture
        .wait_for("Claude Code never woke", |call| call["wake"] == "started")
        .await;
    handle.send(payload(fixture.root.path(), 2, history));
    fixture
        .wait_for("the prompt never reached Claude Code", |call| {
            call["wake"] == "prompted"
        })
        .await;

    handle.send(UiCommand::Cancel);
    let meta = loop {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
            meta,
            ..
        })) = output(&mut handle).await
        {
            break meta.unwrap();
        }
    };
    assert!(meta.interrupted);
    let prompt = fixture
        .calls()
        .into_iter()
        .find(|call| call["type"] == "user" && call["message"].to_string().contains("turn 2"))
        .unwrap();
    fixture
        .wait_for("the prompt was not withdrawn", |call| {
            call["withdrawn"] == prompt["uuid"]
        })
        .await;
}

#[tokio::test]
#[serial(claude_code)]
async fn models_are_listed_by_claude_code_and_cached_until_it_changes() {
    let fixture = Fixture::new("text");
    assert!(super::cached_models().is_empty());
    assert!(super::models_stale());

    let listed = super::refresh_models().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "opus");
    assert_eq!(listed[0].display_name.as_deref(), Some("Opus 5.5"));
    assert_eq!(super::cached_models(), listed);
    assert!(!super::models_stale());
    assert!(fixture.calls().iter().all(|call| call["type"] != "user"));

    let executable = fixture.root.path().join("claude");
    let mut script = std::fs::read_to_string(&executable).unwrap();
    script.push_str("\n# updated\n");
    std::fs::write(&executable, script).unwrap();
    assert!(super::models_stale());
}

#[tokio::test]
#[serial(claude_code)]
async fn usage_is_reported_by_claude_code_without_a_model_request() {
    let fixture = Fixture::new("text");
    let usage = super::usage(&smelt_llm::http_client()).await.unwrap();
    let rows: Vec<_> = usage
        .limits
        .iter()
        .map(|row| (row.label.as_str(), row.used, row.limit))
        .collect();
    assert_eq!(rows, [("5h limit", 42, 100)]);
    assert_eq!(
        usage.reset_credits, None,
        "signed out of Claude, so no resets"
    );
    assert!(fixture.calls().iter().all(|call| call["type"] != "user"));
}

#[tokio::test]
#[serial(claude_code)]
async fn context_windows_are_asked_of_claude_code_on_each_model_once() {
    let fixture = Fixture::new("text");
    assert_eq!(super::context_window("opus").await, Ok(Some(1_000_000)));
    assert_eq!(super::context_window("sonnet").await, Ok(Some(200_000)));
    assert_eq!(super::context_window("opus").await, Ok(Some(1_000_000)));

    let calls = fixture.calls();
    let launches: Vec<_> = calls
        .iter()
        .filter_map(|call| call["argv"].as_array())
        .map(|argv| {
            let at = argv.iter().position(|arg| arg == "--model").unwrap();
            argv[at + 1].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(launches, ["opus", "sonnet"], "each model launches once");
    assert!(calls.iter().all(|call| call["type"] != "user"));
}

#[tokio::test]
#[serial(claude_code)]
async fn sessions_record_the_models_claude_code_lists() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    finish(&mut handle, &mut Vec::new()).await;

    let cached: Vec<_> = super::cached_models()
        .into_iter()
        .map(|model| model.id)
        .collect();
    assert_eq!(cached, ["opus"]);
    assert!(!super::models_stale());
}

#[tokio::test]
#[serial(claude_code)]
async fn missing_executable_and_invalid_transport_fail_without_http_fallback() {
    let fixture = Fixture::new("text");
    assert!(super::installed());
    std::env::set_var(
        "SMELT_CLAUDE_CODE_EXECUTABLE",
        fixture.root.path().join("missing"),
    );
    assert!(!super::installed());
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    loop {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
            message,
            ..
        })) = output(&mut handle).await
        {
            assert!(message.contains("Install Claude Code"));
            break;
        }
    }
    let mut request = payload(fixture.root.path(), 2, Vec::new());
    if let UiCommand::StartTurn(payload) = &mut request {
        payload.model_target.api_base = "http://127.0.0.1:1".into();
    }
    handle.send(request);
    loop {
        if let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
            message,
            ..
        })) = output(&mut handle).await
        {
            assert!(message.contains("remove api_base"));
            break;
        }
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn usage_limit_pauses_the_turn_until_its_reset() {
    let fixture = Fixture::new("usage-limit");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => {
                assert!(
                    !format!("{:?}", delta.items).contains("hit your"),
                    "{delta:?}"
                );
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                kind,
                retry_at_ms,
            })) => {
                assert!(
                    message.contains("You've hit your 5-hour limit"),
                    "{message}"
                );
                assert_eq!(kind, Some(protocol::ModelErrorKind::Quota));
                let retry_at = retry_at_ms.unwrap() / 1000;
                assert!((started..=started + 2).contains(&retry_at), "{retry_at}");
                break;
            }
            _ => {}
        }
    }
}

async fn auxiliary_ask(
    fixture: &Fixture,
    response_format: Option<protocol::AskResponseFormat>,
) -> Result<String, ModelError> {
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(payload) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: 42,
        system: "title".into(),
        messages: vec![protocol::Message::user(Content::text("test"))],
        target: payload.model_target,
        request_config: Default::default(),
        response_format,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        tools: Vec::new(),
        mode: protocol::AgentMode::default(),
        session_id: "test-session".into(),
        stream: true,
        visible_retries: false,
        inherited: None,
        reply: protocol::AskReply::Any,
    })));
    loop {
        if let EngineOutput::Event(EngineEvent::EngineAskResponse { id, message, error }) =
            output(&mut handle).await
        {
            assert_eq!(id, 42);
            return match error {
                Some(error) => Err(error),
                None => Ok(message.unwrap().content.unwrap().as_text().to_owned()),
            };
        }
    }
}

/// Asks a side question that inherits `history`, as `/btw` does.
async fn side_question(
    handle: &mut crate::EngineHandle,
    root: &Path,
    history: &[HistoryItem],
) -> String {
    let question = protocol::Message::user(Content::text("side question"));
    side_request(handle, root, history, vec![question]).await
}

/// Continues `history` with `messages` without touching the session.
async fn side_request(
    handle: &mut crate::EngineHandle,
    root: &Path,
    history: &[HistoryItem],
    messages: Vec<protocol::Message>,
) -> String {
    let UiCommand::StartTurn(payload) = payload(root, 1, Vec::new()) else {
        unreachable!()
    };
    let inherited = protocol::InheritedHistory {
        identity: identity(history),
        items: history.to_vec(),
        artifact_dir: payload.artifact_dir,
    };
    handle.send(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: 42,
        system: "side".into(),
        messages,
        target: payload.model_target,
        request_config: Default::default(),
        response_format: None,
        reasoning_effort: ReasoningEffort::Off,
        fast_mode: false,
        tools: Vec::new(),
        mode: protocol::AgentMode::default(),
        session_id: "test-session".into(),
        stream: false,
        visible_retries: false,
        inherited: Some(std::sync::Arc::new(inherited)),
        reply: protocol::AskReply::Any,
    })));
    loop {
        if let EngineOutput::Event(EngineEvent::EngineAskResponse {
            id: 42,
            message,
            error,
        }) = output(handle).await
        {
            assert!(error.is_none(), "{error:?}");
            return message.unwrap().content.unwrap().as_text().to_owned();
        }
    }
}

impl Fixture {
    /// The arguments and prompt of the latest side request.
    fn side_request(&self) -> (Vec<String>, String) {
        let calls = self.calls();
        let argv = calls
            .iter()
            .filter_map(|call| call["argv"].as_array())
            .rfind(|argv| argv.iter().any(|arg| arg == "--no-session-persistence"))
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect();
        let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap()["message"]
            ["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        (argv, prompt)
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn side_question_forks_native_session_at_last_answer() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;

    let answer = side_question(&mut handle, fixture.root.path(), &history).await;
    assert_eq!(answer, "fixture answer café 🌱");
    let (argv, prompt) = fixture.side_request();
    let has = |arg: &str| argv.iter().any(|value| value == arg);
    assert!(has("--resume=12345678-1234-4234-8234-123456789abc"));
    assert!(has("--resume-session-at=final") && has("--fork-session"));
    assert_eq!(
        prompt, "side question",
        "the fork already holds the history"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn side_follow_up_adds_the_earlier_exchange_to_the_fork() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;

    let messages = vec![
        protocol::Message::user(Content::text("side question")),
        protocol::Message::assistant(Some(Content::text("side answer")), None, None),
        protocol::Message::user(Content::text("follow-up")),
    ];
    side_request(&mut handle, fixture.root.path(), &history, messages).await;
    let (argv, prompt) = fixture.side_request();
    assert!(argv.iter().any(|arg| arg == "--fork-session"));
    assert!(prompt.contains("User: side question"), "{prompt}");
    assert!(prompt.contains("side answer"), "{prompt}");
    assert!(prompt.ends_with("\n\nfollow-up"), "{prompt}");
    assert!(
        !prompt.contains("fixture answer"),
        "the fork already holds the history: {prompt}"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn side_question_during_turn_forks_at_latest_message() {
    let fixture = Fixture::new("hang-in-second-turn");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    while !matches!(
        output(&mut handle).await,
        EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::ToolStarted { .. }))
    ) {}

    side_question(&mut handle, fixture.root.path(), &history).await;
    let (argv, prompt) = fixture.side_request();
    let has = |arg: &str| argv.iter().any(|value| value == arg);
    assert!(has("--resume-session-at=working") && has("--fork-session"));
    assert_eq!(prompt, "side question");
}

#[tokio::test]
#[serial(claude_code)]
async fn side_question_without_native_session_imports_readable_history() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let history = [HistoryItem::user(Content::text("earlier question"))];

    side_question(&mut handle, fixture.root.path(), &history).await;
    let (argv, prompt) = fixture.side_request();
    assert!(!argv.iter().any(|arg| arg.starts_with("--resume")));
    assert!(
        prompt.starts_with("Previous conversation, imported from smelt."),
        "{prompt}"
    );
    assert!(prompt.contains("User: earlier question"), "{prompt}");
    assert!(prompt.ends_with("End of previous conversation.\n\nside question"));
}

#[tokio::test]
#[serial(claude_code)]
async fn auxiliary_request_uses_schema_and_disables_tools() {
    let fixture = Fixture::new("text");
    let answer = auxiliary_ask(
        &fixture,
        Some(protocol::AskResponseFormat {
            name: "title".into(),
            schema: json!({"type":"object"}),
        }),
    )
    .await;
    assert_eq!(answer.unwrap(), "{\"title\":\"fixture title\"}");
    let calls = fixture.calls();
    let args = calls[0]["argv"].as_array().unwrap();
    let tool_flag = args.iter().position(|arg| arg == "--tools").unwrap();
    assert_eq!(args[tool_flag + 1], "");
    assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
    assert!(args.iter().any(|arg| arg == "--no-session-persistence"));
    assert!(args.iter().any(|arg| arg == "--safe-mode"));
    assert!(args.iter().any(|arg| arg == "--json-schema"));
}

#[tokio::test]
#[serial(claude_code)]
async fn auxiliary_text_request_answers_with_text_not_structured_output() {
    let fixture = Fixture::new("text");
    let answer = auxiliary_ask(&fixture, None).await;
    assert_eq!(answer.unwrap(), "fixture answer café 🌱");
}

#[tokio::test]
#[serial(claude_code)]
async fn auxiliary_request_keeps_text_the_result_dropped() {
    let fixture = Fixture::new("aux-empty-result");
    let answer = auxiliary_ask(&fixture, None).await;
    assert_eq!(answer.unwrap(), "side answer");
}

#[tokio::test]
#[serial(claude_code)]
async fn auxiliary_request_without_text_reports_why() {
    let fixture = Fixture::new("aux-no-answer");
    let error = auxiliary_ask(&fixture, None).await.unwrap_err();
    assert_eq!(error.kind, protocol::ModelErrorKind::EmptyAnswer);
    assert_eq!(
        error.message,
        "The model returned no answer (stop reason: refusal)"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn permission_mode_change_rejects_pending_evaluation_and_approval() {
    for ask in [false, true] {
        let fixture = Fixture::new("permission");
        let mut handle = fixture.handle();
        handle.send(payload(fixture.root.path(), 1, Vec::new()));
        let mut history = Vec::new();
        loop {
            match output(&mut handle).await {
                EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                    delta,
                    ..
                })) => history.extend(delta.items),
                EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                    if !ask {
                        handle.send(UiCommand::SetMode {
                            mode: protocol::AgentMode::parse("plan").unwrap(),
                        });
                        handle.send(UiCommand::SetMode {
                            mode: protocol::AgentMode::read(),
                        });
                    }
                    reply
                        .send(ToolEvaluation {
                            decision: if ask { Decision::Ask } else { Decision::Allow },
                            metadata: Default::default(),
                        })
                        .ok();
                    if !ask {
                        break;
                    }
                }
                EngineOutput::Event(EngineEvent::RequestPermission { request_id, .. }) => {
                    handle.send(UiCommand::SetMode {
                        mode: protocol::AgentMode::parse("plan").unwrap(),
                    });
                    handle.send(UiCommand::SetMode {
                        mode: protocol::AgentMode::read(),
                    });
                    handle.send(UiCommand::PermissionDecision {
                        request_id,
                        approved: true,
                        message: None,
                    });
                    break;
                }
                _ => {}
            }
        }
        finish(&mut handle, &mut history).await;
        let calls = fixture.calls();
        let response = calls
            .iter()
            .find(|call| call["response"]["request_id"] == "permission")
            .unwrap();
        assert_eq!(
            response["response"]["response"]["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn cancelled_reads_preserve_fragmented_utf8_frames() {
    let fixture = Fixture::new("fragmented");
    let UiCommand::StartTurn(payload) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    let mut process = Process::spawn(transport::LaunchOptions {
        cwd: fixture.root.path(),
        launcher: None,
        target: &payload.model_target,
        mode: &payload.mode,
        effort: &payload.reasoning_effort,
        resume: None,
        resume_at: None,
        prompt: None,
        override_prompt: None,
        plans_directory: None,
        loaded_files: &[],
        disallowed_tools: &[],
        tools: false,
        persist_session: false,
        fast_mode: false,
        env: &HashMap::new(),
        schema: None,
    })
    .unwrap();
    process
        .write(control("smelt-init", json!({"subtype":"initialize"})))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut cancellations = 0;
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        match tokio::time::timeout(Duration::from_millis(1), process.read()).await {
            Err(_) => cancellations += 1,
            Ok(Ok(Some(frame))) if frame["type"] == "control_response" => process
                .write(user_message(vec![json!({"type":"text","text":"hello"})]))
                .await
                .unwrap(),
            Ok(Ok(Some(frame))) if frame["type"] == "result" => {
                assert_eq!(frame["result"], "fixture answer café 🌱");
                break;
            }
            Ok(Ok(Some(_))) => {}
            other => panic!("unexpected transport result: {other:?}"),
        }
    }
    assert!(cancellations > 10);
    process.close().await;
}

#[test]
fn reasoning_parts_finish_without_repeating_per_block_messages() {
    let (tx, _, mut rx) = crate::output_channel();
    let mut transcript = Transcript::new(tx, "claude-code".into(), 1, 0);
    let stream = |event| json!({"type":"stream_event", "event":event});
    transcript.frame(
        &stream(json!({"type":"message_start","message":{"id":"same-message"}})),
        0,
    );
    for (index, kind, text) in [(0, "thinking", "think"), (1, "text", "answer")] {
        transcript.frame(
            &stream(
                json!({"type":"content_block_start","index":index,"content_block":{"type":kind}}),
            ),
            0,
        );
        let delta = if kind == "thinking" {
            json!({"type":"thinking_delta","thinking":text})
        } else {
            json!({"type":"text_delta","text":text})
        };
        transcript.frame(
            &stream(json!({"type":"content_block_delta","index":index,"delta":delta})),
            0,
        );
        transcript.frame(
            &stream(json!({"type":"content_block_stop","index":index})),
            0,
        );
        let block = if kind == "thinking" {
            json!({"type":kind,"thinking":text})
        } else {
            json!({"type":kind,"text":text})
        };
        transcript.frame(&json!({"type":"assistant","uuid":format!("block-{index}"),"message":{"id":"same-message","content":[block]}}), 0);
    }
    transcript.finish();
    let mut events = Vec::new();
    while let Ok(EngineOutput::Event(event)) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                protocol::EngineEvent::Turn(TurnEvent::TextDelta { .. })
            ))
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|event| matches!(event, protocol::EngineEvent::Turn(TurnEvent::ReasoningPartFinished { content, .. }) if content == "think")).count(), 1);
    assert!(!events.iter().any(|event| matches!(
        event,
        protocol::EngineEvent::Turn(TurnEvent::Reasoning { .. })
    )));
    assert_eq!(transcript.committed.len(), 2);
}

#[test]
fn native_tools_start_as_their_smelt_counterpart_and_report_execution_time() {
    let (tx, _, mut rx) = crate::output_channel();
    let mut transcript = Transcript::new(tx, "claude-code".into(), 1, 0);
    let stream = |event| json!({"type":"stream_event", "event":event});
    // Claude Code's real order: the complete message precedes the block stop.
    transcript.frame(
        &stream(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash"}})),
        1_000,
    );
    transcript.frame(
        &json!({"type":"assistant","uuid":"a1","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls","timeout":5000,"run_in_background":false}}]}}),
        2_000,
    );
    transcript.frame(
        &stream(json!({"type":"content_block_stop","index":0})),
        2_000,
    );
    transcript.frame(
        &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a.txt"}]}}),
        3_500,
    );
    let mut events = Vec::new();
    while let Ok(EngineOutput::Event(event)) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events.iter().any(|event| matches!(
        event,
        protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftFinished { .. })
    )));
    assert!(events.iter().any(|event| matches!(event,
        protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftStarted { tool_name: Some(name), native: true, .. }) if name == "bash")));
    let args = events
        .iter()
        .find_map(|event| match event {
            protocol::EngineEvent::Turn(TurnEvent::ToolStarted {
                tool_name,
                args,
                called_at_ms: 2_000,
                ..
            }) if tool_name == "bash" => Some(args),
            _ => None,
        })
        .expect("native Bash starts as bash");
    assert_eq!(args.get("command"), Some(&json!("ls")));
    assert_eq!(args.get("timeout_ms"), Some(&json!(5000)));
    assert_eq!(args.get("run_mode"), Some(&json!("foreground")));
    assert!(events.iter().any(|event| matches!(
        event,
        protocol::EngineEvent::Turn(TurnEvent::ToolFinished {
            elapsed_ms: Some(1_500),
            ..
        })
    )));
    let [HistoryItem::Assistant(step)] = transcript.committed.as_slice() else {
        panic!("one committed step: {:?}", transcript.committed);
    };
    let tool = &step.invocations[0];
    assert_eq!(tool.name, "bash");
    assert_eq!(tool.elapsed_ms, Some(1_500));
    assert_eq!(tool.provider, None);
}

#[test]
fn untranslated_native_tools_are_shown_under_their_provider() {
    let (tx, _, mut rx) = crate::output_channel();
    let mut transcript = Transcript::new(tx, "claude".into(), 1, 0);
    transcript.frame(
        &json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"ToolSearch"}}}),
        1_000,
    );
    transcript.frame(
        &json!({"type":"assistant","uuid":"a1","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"ToolSearch","input":{"query":"select:Read"}}]}}),
        1_000,
    );
    transcript.frame(
        &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"found"}]}}),
        2_000,
    );
    let mut events = Vec::new();
    while let Ok(EngineOutput::Event(event)) = rx.try_recv() {
        events.push(event);
    }
    assert!(events.iter().any(|event| matches!(event,
        protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftStarted { tool_name: Some(name), native: true, .. }) if name == "claude/ToolSearch")));
    assert!(events.iter().any(|event| matches!(event,
        protocol::EngineEvent::Turn(TurnEvent::ToolStarted { tool_name, .. }) if tool_name == "claude/ToolSearch")));
    let [HistoryItem::Assistant(step)] = transcript.committed.as_slice() else {
        panic!("one committed step: {:?}", transcript.committed);
    };
    let tool = &step.invocations[0];
    assert_eq!(tool.name, "ToolSearch");
    assert_eq!(tool.provider.as_deref(), Some("claude"));
    assert_eq!(tool.displayed_name(), "claude/ToolSearch");
}

#[tokio::test]
#[serial(claude_code)]
async fn native_edits_show_the_file_as_it_was_around_the_call() {
    let fixture = Fixture::new("native-edit");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                reply
                    .send(ToolEvaluation {
                        decision: Decision::Allow,
                        metadata: Default::default(),
                    })
                    .ok();
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            _ => {}
        }
    }
    let tool = history
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant(step) => step.invocations.first(),
            _ => None,
        })
        .expect("the edit call");
    assert_eq!(tool.name, "edit_file");
    let fields: Vec<_> = tool
        .result
        .display_content
        .iter()
        .map(|field| (field.name.as_str(), field.content.as_str()))
        .collect();
    assert_eq!(
        fields,
        [
            ("old_content", "func main() {\n\ta := 1\n}\n"),
            ("new_content", "func main() {\n\ta := 10\n}\n"),
        ]
    );
}

#[test]
fn native_tools_of_their_own_keep_their_structured_result() {
    let (tx, _, _rx) = crate::output_channel();
    let mut transcript = Transcript::new(tx, "claude-code".into(), 1, 0);
    let call = |id: &str, name: &str, input: Value| json!({"type":"assistant","uuid":id,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}});
    let result = |id: &str, text: &str, structured: Value| json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":text}]},"tool_use_result":structured});
    let task = json!({"task":{"id":"3","subject":"Ship it"}});
    transcript.frame(
        &call("t1", "TaskCreate", json!({"subject":"Ship it"})),
        1_000,
    );
    transcript.frame(&result("t1", "Task #3 created", task.clone()), 1_100);
    // A shared tool's result reads as the smelt tool's, from its text alone.
    let read = json!({"type":"text","file":{"filePath":"/w/a.txt","content":"a"}});
    transcript.frame(&call("t2", "Read", json!({"file_path":"/w/a.txt"})), 1_200);
    transcript.frame(&result("t2", "1\ta", read), 1_300);
    let results: Vec<_> = transcript
        .committed
        .iter()
        .flat_map(|item| match item {
            HistoryItem::Assistant(step) => {
                step.invocations.iter().map(|tool| &tool.result).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(results[0].metadata, Some(json!({"native": task})));
    assert_eq!(results[1].metadata, None);
}

#[test]
fn results_keep_their_images_with_and_without_text() {
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}});
    for (content, shown) in [
        (json!([image]), "[image: image/png]"),
        (json!([{"type":"text","text":"a chart"}, image]), "a chart"),
    ] {
        let (tx, _, _rx) = crate::output_channel();
        let mut transcript = Transcript::new(tx, "claude-code".into(), 1, 0);
        transcript.frame(
            &json!({"type":"assistant","uuid":"t1","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/w/a.png"}}]}}),
            1_000,
        );
        transcript.frame(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":content}]}}),
            1_100,
        );
        let HistoryItem::Assistant(step) = &transcript.committed[0] else {
            panic!("expected the read's step");
        };
        let result = &step.invocations[0].result;
        assert_eq!(result.content, shown);
        let url = "data:image/png;base64,iVBORw0KGgo=";
        assert_eq!(result.attachments[0].data_url(), url);
    }
}

#[test]
fn cumulative_cost_and_model_usage_are_counted_once() {
    let (tx, _, mut rx) = crate::output_channel();
    let mut tracker = UsageTracker::default();
    for count in [1, 2] {
        tracker.emit(&tx, "claude-code", "sonnet", &json!({"total_cost_usd":0.01 * count as f64,"modelUsage":{"sonnet":{"inputTokens":5 * count,"outputTokens":8 * count,"cacheReadInputTokens":3 * count,"cacheCreationInputTokens":2 * count}}}), false, Some(18));
        let EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TokenUsage(
            protocol::RequestUsage {
                usage, cost_usd, ..
            },
        ))) = rx.try_recv().unwrap()
        else {
            unreachable!()
        };
        assert_eq!(usage.prompt_tokens, Some(5));
        assert_eq!(usage.completion_tokens, Some(8));
        assert_eq!(usage.cache_read_tokens, Some(3));
        assert_eq!(usage.context_tokens, Some(18));
        assert!((cost_usd.unwrap() - 0.01).abs() < f64::EPSILON);
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn workspace_change_moves_claude_code_and_continues_the_turn() {
    let fixture = Fixture::new("move");
    let destination = fixture.root.path().join("new-workspace");
    std::fs::create_dir(&destination).unwrap();
    let mut handle = fixture.handle();
    let request = |turn, history| {
        let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), turn, history) else {
            unreachable!()
        };
        request.tools.push(
            serde_json::from_value(
                json!({"name":"fixture_tool", "description":"fixture", "parameters":{"type":"object"}}),
            )
            .unwrap(),
        );
        UiCommand::StartTurn(request)
    };
    handle.send(request(1, Vec::new()));
    let mut history = Vec::new();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(EngineEvent::ToolEvaluationRequest { request_id, .. }) => handle
                .send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision: Decision::Allow,
                        metadata: Default::default(),
                    },
                }),
            EngineOutput::Event(EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            }) => {
                handle.send(UiCommand::UpdateAgentProjectContext(Box::new(
                    protocol::AgentProjectContext {
                        cwd: destination.clone(),
                        system_prompt: String::new(),
                        tools: Vec::new(),
                    },
                )));
                handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome::ok("fixture-mcp-ok"),
                });
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert!(!finish(&mut handle, &mut history).await.interrupted);
    // The interruption is Claude Code's alone: the turn reads as one answer.
    let [.., HistoryItem::Assistant(tool), HistoryItem::Assistant(answer)] = history.as_slice()
    else {
        panic!("{history:?}")
    };
    assert_eq!(tool.invocations[0].result.content, "fixture-mcp-ok");
    assert_eq!(
        answer
            .content
            .as_ref()
            .map(Content::text_content)
            .as_deref(),
        Some("fixture answer café 🌱")
    );
    assert!(fixture
        .calls()
        .iter()
        .any(|call| call["message"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(destination.to_str().unwrap()))));
    assert!(session::load(
        &fixture.root.path().join("artifacts/test-session"),
        &destination,
        &identity(&history)
    )
    .is_some());
    handle.send(request(2, history.clone()));
    finish(&mut handle, &mut history).await;
    let launches = fixture
        .calls()
        .iter()
        .filter(|call| call.get("argv").is_some())
        .count();
    assert_eq!(launches, 1, "the moved process serves the next turn");
}

#[tokio::test]
#[serial(claude_code)]
async fn smelt_tool_approval_keeps_its_smelt_identity() {
    let fixture = Fixture::new("mcp");
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    request.tools.push(
        serde_json::from_value(
            json!({"name":"fixture_tool", "description":"fixture", "parameters":{"type":"object"}}),
        )
        .unwrap(),
    );
    handle.send(UiCommand::StartTurn(request));
    let mut history = Vec::new();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(EngineEvent::ToolEvaluationRequest { request_id, .. }) => handle
                .send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision: Decision::Ask,
                        metadata: Default::default(),
                    },
                }),
            EngineOutput::Event(EngineEvent::RequestPermission {
                request_id,
                tool_name,
                provider,
                ..
            }) => {
                assert_eq!(tool_name, "fixture_tool");
                assert_eq!(provider, None);
                handle.send(UiCommand::PermissionDecision {
                    request_id,
                    approved: true,
                    message: None,
                });
            }
            EngineOutput::Event(EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            }) => {
                handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome::ok("fixture-mcp-ok"),
                });
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    finish(&mut handle, &mut history).await;
}

#[tokio::test]
#[serial(claude_code)]
async fn native_plan_approval_survives_mode_echo_and_keeps_native_identity() {
    let fixture = Fixture::new("plan");
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    request.tools.push(serde_json::from_value(json!({"name":"present_plan", "description":"plan UI", "parameters":{}, "modes":["plan"]})).unwrap());
    handle.send(UiCommand::StartTurn(request));
    let mut history = Vec::new();
    let mut entered_plan = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::NativeModeChanged { mode, .. }) => {
                assert_eq!(mode.as_str(), "plan");
                entered_plan = true;
                handle.send(UiCommand::SetMode { mode });
            }
            EngineOutput::Event(EngineEvent::ToolEvaluationRequest {
                request_id,
                mode,
                tool_name,
                ..
            }) => {
                assert!(entered_plan);
                assert_eq!(mode.as_str(), "plan");
                assert_eq!(tool_name, "present_plan");
                handle.send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision: Decision::Allow,
                        metadata: Default::default(),
                    },
                });
            }
            EngineOutput::Event(EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            }) => {
                assert_eq!(call_id, "interaction-tool");
                handle.send(UiCommand::SetMode {
                    mode: protocol::AgentMode::read(),
                });
                handle.send(UiCommand::ToolResult {
                    request_id,
                    invocation_id,
                    call_id,
                    outcome: protocol::ToolOutcome {
                        content: "approved plan".into(),
                        is_error: false,
                        metadata: Some(json!({"action":"approve"})),
                        display_content: vec![protocol::ToolDisplayContent::new(
                            "plan",
                            "# Fixture plan".into(),
                        )],
                        attachments: Vec::new(),
                    },
                });
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    finish(&mut handle, &mut history).await;
    let calls = fixture.calls();
    let response = calls
        .iter()
        .find(|call| call["response"]["request_id"] == "interaction")
        .unwrap();
    assert_eq!(response["response"]["response"]["behavior"], "allow");
    let invocation = history
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant(step) => step.invocations.first(),
            _ => None,
        })
        .unwrap();
    assert_eq!(invocation.name, "present_plan");
    assert_eq!(invocation.call_id, "interaction-tool");
    assert_eq!(
        invocation.result.metadata.as_ref().unwrap()["action"],
        "approve"
    );
    assert_eq!(
        invocation.result.display_content[0].content.as_str(),
        "# Fixture plan"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn native_question_policy_change_rejects_stale_evaluation() {
    let fixture = Fixture::new("question");
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    request.tools.push(
        serde_json::from_value(
            json!({"name":"ask_user_question", "description":"question UI", "parameters":{}}),
        )
        .unwrap(),
    );
    handle.send(UiCommand::StartTurn(request));
    let mut history = Vec::new();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::ToolEvaluationRequest { request_id, .. }) => {
                handle.send(UiCommand::SetMode {
                    mode: protocol::AgentMode::parse("plan").unwrap(),
                });
                handle.send(UiCommand::SetMode {
                    mode: protocol::AgentMode::read(),
                });
                handle.send(UiCommand::ToolEvaluationResponse {
                    request_id,
                    evaluation: ToolEvaluation {
                        decision: Decision::Allow,
                        metadata: Default::default(),
                    },
                });
                break;
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            _ => {}
        }
    }
    finish(&mut handle, &mut history).await;
    let calls = fixture.calls();
    let response = calls
        .iter()
        .find(|call| call["response"]["request_id"] == "interaction")
        .unwrap();
    assert_eq!(response["response"]["response"]["behavior"], "deny");
}

#[tokio::test]
#[serial(claude_code)]
async fn cancelled_native_control_ignores_late_permission_response() {
    let fixture = Fixture::new("permission-cancelled");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    let mut pending = None;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => {
                pending = Some(reply)
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TextDelta { .. })) => {
                let _ = pending.take().unwrap().send(ToolEvaluation {
                    decision: Decision::Allow,
                    metadata: Default::default(),
                });
                break;
            }
            _ => {}
        }
    }
    finish(&mut handle, &mut history).await;
    assert!(!fixture
        .calls()
        .iter()
        .any(|call| call["response"]["request_id"] == "cancelled-permission"));
    let invocation = history
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant(step) => step.invocations.first(),
            _ => None,
        })
        .unwrap();
    assert!(invocation.result.is_error);
}

#[tokio::test]
#[serial(claude_code)]
async fn ephemeral_turns_keep_context_without_native_persistence_or_links() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    for turn in 1..=2 {
        let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), turn, history.clone())
        else {
            unreachable!()
        };
        request.ephemeral = true;
        handle.send(UiCommand::StartTurn(request));
        finish(&mut handle, &mut history).await;
    }
    assert!(!fixture.root.path().join("sessions/claude-code").exists());
    let calls = fixture.calls();
    let launches: Vec<_> = calls
        .iter()
        .filter(|call| call.get("argv").is_some())
        .collect();
    assert_eq!(launches.len(), 1, "the live process keeps the context");
    let args = launches[0]["argv"].as_array().unwrap();
    assert!(args.iter().any(|arg| arg == "--no-session-persistence"));
    assert!(!args.iter().any(|arg| arg == "--safe-mode"));
    let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap();
    assert_eq!(prompt["message"]["content"][0]["text"], "turn 2");
}

#[tokio::test]
#[serial(claude_code)]
async fn claude_code_skips_instruction_files_that_smelt_sends() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    let shared = fixture.root.path().join("AGENTS.md");
    let local = fixture.root.path().join("AGENTS.local.md");
    let link = fixture.root.path().join("linked/AGENTS.md");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::fs::write(&shared, "rules").unwrap();
    std::os::unix::fs::symlink(&shared, &link).unwrap();
    let file_sets = [
        vec![],
        vec![shared.clone()],
        vec![shared.clone()],
        vec![shared.clone(), local.clone()],
        vec![link.clone()],
    ];
    for (turn, files) in (1..).zip(&file_sets) {
        let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), turn, history.clone())
        else {
            unreachable!()
        };
        request.native_prompt = protocol::NativeSystemPrompt {
            override_prompt: None,
            append: "Instructions from AGENTS.md:\nrules".into(),
            loaded_files: files.clone(),
        };
        handle.send(UiCommand::StartTurn(request));
        finish(&mut handle, &mut history).await;
    }
    let calls = fixture.calls();
    let excludes: Vec<Option<Value>> = calls
        .iter()
        .filter_map(|call| call["argv"].as_array())
        .map(|argv| {
            let at = argv.iter().position(|arg| arg == "--settings").unwrap();
            let settings: Value = serde_json::from_str(argv[at + 1].as_str().unwrap()).unwrap();
            settings.get("claudeMdExcludes").cloned()
        })
        .collect();
    let canonical = std::fs::canonicalize(&shared).unwrap();
    assert_eq!(
        excludes,
        vec![
            None,
            Some(json!([shared])),
            Some(json!([shared, local])),
            Some(json!([link, canonical])),
        ],
        "a changed file set relaunches; the same set keeps the process"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn turns_share_one_process_until_launch_settings_change() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    for turn in 1..=4 {
        let UiCommand::StartTurn(mut request) = payload(fixture.root.path(), turn, history.clone())
        else {
            unreachable!()
        };
        if turn >= 2 {
            request.mode = protocol::AgentMode::parse("plan").unwrap();
        }
        request.reasoning_effort = match turn {
            3 => ReasoningEffort::High,
            4 => ReasoningEffort::Low,
            _ => ReasoningEffort::Off,
        };
        handle.send(UiCommand::StartTurn(request));
        finish(&mut handle, &mut history).await;
    }
    let calls = fixture.calls();
    let launches: Vec<_> = calls
        .iter()
        .filter(|call| call.get("argv").is_some())
        .collect();
    assert_eq!(launches.len(), 2, "only turning thinking on relaunches");
    assert!(launches[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str().is_some_and(|arg| arg.starts_with("--resume="))));
    let thinking_display = |launch: &Value| {
        let argv = launch["argv"].as_array().unwrap();
        argv.iter()
            .position(|arg| arg == "--thinking-display")
            .map(|at| argv[at + 1].clone())
    };
    assert_eq!(thinking_display(launches[0]), None);
    assert_eq!(
        thinking_display(launches[1]),
        Some(json!("summarized")),
        "thinking launches ask for visible thinking text"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["request"]["subtype"] == "set_permission_mode")
            .count(),
        1,
        "a live process switches modes in place"
    );
    let flags: Vec<_> = calls
        .iter()
        .filter(|call| call["request"]["subtype"] == "apply_flag_settings")
        .map(|call| &call["request"]["settings"])
        .collect();
    assert_eq!(
        flags,
        [&json!({"effortLevel": "low"})],
        "effort changes in place"
    );
    let prompts: Vec<_> = calls
        .iter()
        .filter(|call| call["type"] == "user")
        .map(|call| call["message"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(prompts, ["turn 1", "turn 2", "turn 3", "turn 4"]);
}

#[tokio::test]
#[serial(claude_code)]
async fn live_model_switches_are_tracked_for_the_next_turn() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    let UiCommand::StartTurn(request) = payload(fixture.root.path(), 1, history.clone()) else {
        unreachable!()
    };
    let mut target = request.model_target.clone();
    handle.send(UiCommand::StartTurn(request));
    finish(&mut handle, &mut history).await;
    target.model = "opus".into();
    handle.send(UiCommand::SetTurnModel {
        target: Box::new(target),
        system_prompt: String::new(),
    });
    let recount = loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::ContextTokens { tokens }) => break tokens,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    };
    assert_eq!(
        recount, 1234,
        "a switch recounts the context for the new model"
    );
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;
    let models: Vec<_> = fixture
        .calls()
        .iter()
        .filter(|call| call["request"]["subtype"] == "set_model")
        .map(|call| call["request"]["model"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(models, ["opus", "sonnet"]);
}

#[tokio::test]
#[serial(claude_code)]
async fn rewinding_to_an_earlier_answer_forks_the_native_session_there() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    let mut history = Vec::new();
    handle.send(payload(fixture.root.path(), 1, history.clone()));
    finish(&mut handle, &mut history).await;
    let first_turn = history.len();
    handle.send(payload(fixture.root.path(), 2, history.clone()));
    finish(&mut handle, &mut history).await;

    history.truncate(first_turn);
    handle.send(payload(fixture.root.path(), 3, history.clone()));
    finish(&mut handle, &mut history).await;
    let calls = fixture.calls();
    let launches: Vec<_> = calls
        .iter()
        .filter_map(|call| call["argv"].as_array())
        .collect();
    assert_eq!(launches.len(), 2, "the rewind relaunches once");
    let has = |arg: &str| launches[1].iter().any(|value| value == arg);
    assert!(launches[1]
        .iter()
        .any(|arg| arg.as_str().is_some_and(|arg| arg.starts_with("--resume="))));
    assert!(has("--resume-session-at=final") && has("--fork-session"));
    let prompt = calls.iter().rfind(|call| call["type"] == "user").unwrap();
    assert_eq!(prompt["message"]["content"][0]["text"], "turn 3");
}

fn allow(reply: tokio::sync::oneshot::Sender<ToolEvaluation>) {
    let _ = reply.send(ToolEvaluation {
        decision: Decision::Allow,
        metadata: Default::default(),
    });
}

fn read_shell() -> UiCommand {
    UiCommand::ReadNativeProcess {
        session_id: "test-session".into(),
        id: "claude-code:shell-task".into(),
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn background_shell_keeps_claude_code_until_it_wakes_smelt() {
    let fixture = Fixture::new("shell-background");
    let mut config = EngineConfig::new(
        fixture.root.path().into(),
        Arc::new(protocol::clock::RealClock),
    );
    // Shorter than the first output read, which needs the process.
    config.native_idle_timeout = Duration::from_millis(200);
    let mut handle = crate::start(config, Box::new(smelt_kernel::NoTools));
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut lists = Vec::new();
    let mut history = Vec::new();
    let mut completions = 0;
    let mut woken = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::NativeProcesses { processes }) => {
                lists.push(processes)
            }
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => {
                completions += 1;
                // Outlast the idle timeout before looking at the output.
                tokio::time::sleep(Duration::from_millis(400)).await;
                handle.send(read_shell());
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. }) => {
                panic!("Claude Code was released while its shell ran")
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { working, .. }) => {
                if working && completions == 1 {
                    woken = true;
                } else if !working && woken {
                    break;
                }
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => allow(reply),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(completions, 1);
    // The level lists the shell by its description before it starts.
    let started = &lists.iter().rev().find(|list| !list.is_empty()).unwrap()[0];
    assert_eq!(started.id, "claude-code:shell-task");
    assert_eq!(started.command, "make serve");
    assert!(started.background);
    assert!(lists
        .iter()
        .any(|list| list.first().is_some_and(|shell| shell.output == "tick 1\n")));
    assert_eq!(lists.last().unwrap(), &Vec::new());
    let finished = history
        .iter()
        .position(|item| matches!(item, HistoryItem::Note(_)))
        .expect("the finished shell has a note");
    let HistoryItem::Note(note) = &history[finished] else {
        unreachable!("the position matched a note");
    };
    let ended_at = note
        .delivery_event()
        .and_then(protocol::DeliveryEvent::ended_job)
        .and_then(|(_, _, at)| at)
        .expect("the note says when the shell ended");
    assert_eq!(
        history[finished],
        HistoryItem::note(protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::process_ended(
                "claude-code:shell-task",
                None,
                protocol::JobTermination::Failed,
            )
            .named(Some("make serve".into()))
            .ended_at(ended_at),
            "tick 1\ntick 2",
        ))
    );
    let wake = history
        .iter()
        .position(|item| {
            serde_json::to_string(item)
                .unwrap()
                .contains("SHELL_WAKE_REPLY")
        })
        .expect("Claude Code reports the shell");
    assert!(finished < wake, "the note comes before the report on it");
    let history = serde_json::to_string(&history).unwrap();
    assert_eq!(history.matches("SHELL_WAKE_REPLY").count(), 1);
}

/// Runs a turn after which Claude Code wakes on its own and hits the plan's
/// limit. Returns the notes the host heard before the error, and the error.
async fn limit_hit_between_turns(
    scenario: &str,
) -> (Vec<protocol::DeliveryChannel>, Option<EngineEvent>) {
    let fixture = Fixture::new(scenario);
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut notes = Vec::new();
    let mut error = None;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(8), handle.recv_output())
            .await
            .expect("engine output timed out")
            .expect("engine disconnected");
        match output {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => handle.send(read_shell()),
            EngineOutput::Event(EngineEvent::NativeSessionEvent { session_id, event }) => {
                assert_eq!(session_id, "test-session");
                match *event {
                    protocol::EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })
                        if error.is_none() =>
                    {
                        notes.extend(
                            delta
                                .items
                                .iter()
                                .filter_map(HistoryItem::as_note)
                                .filter_map(protocol::HistoryNote::delivery_event)
                                .map(protocol::DeliveryEvent::channel),
                        );
                    }
                    event @ protocol::EngineEvent::Turn(TurnEvent::TurnError { .. }) => {
                        error = Some(event)
                    }
                    _ => {}
                }
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. }) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => allow(reply),
            _ => {}
        }
    }
    (notes, error)
}

#[tokio::test]
#[serial(claude_code)]
async fn limit_hit_between_turns_reaches_the_host_before_the_session_ends() {
    for (scenario, trigger) in [
        (
            "shell-background-limited",
            protocol::DeliveryChannel::Process,
        ),
        ("peer-message-limited", protocol::DeliveryChannel::Agent),
    ] {
        let (notes, error) = limit_hit_between_turns(scenario).await;
        assert!(notes.contains(&trigger), "{scenario}: {notes:?}");
        assert!(
            matches!(
                error,
                Some(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                    kind: Some(protocol::ModelErrorKind::Quota),
                    retry_at_ms: Some(_),
                    ..
                }))
            ),
            "{scenario}: {error:?}"
        );
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn headless_turns_wait_for_background_shells_and_their_wake() {
    let fixture = Fixture::new("shell-background");
    let mut handle = fixture.handle();
    let UiCommand::StartTurn(mut turn) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    turn.audience = protocol::Audience::HEADLESS;
    handle.send(UiCommand::StartTurn(turn));
    let mut history = Vec::new();
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
                delta,
                ..
            })) => history.extend(delta.items),
            EngineOutput::Event(EngineEvent::NativeProcesses { processes })
                if !processes.is_empty() =>
            {
                handle.send(read_shell())
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => allow(reply),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    let history = serde_json::to_string(&history).unwrap();
    assert_eq!(history.matches("SHELL_WAKE_REPLY").count(), 1);
}

#[tokio::test]
#[serial(claude_code)]
async fn foreground_shell_output_streams_into_its_tool_block() {
    let fixture = Fixture::new("shell-foreground");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut lines = Vec::new();
    let mut foreground = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::ToolOutput {
                call_id,
                line,
                ..
            })) => {
                assert_eq!(call_id, "shell-call");
                lines.push(line);
            }
            EngineOutput::Event(EngineEvent::NativeProcesses { processes }) => {
                foreground |= processes.first().is_some_and(|shell| !shell.background);
            }
            EngineOutput::HostCall(HostCall::NativeToolEvaluation { reply, .. }) => allow(reply),
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => break,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            _ => {}
        }
    }
    assert!(foreground);
    assert_eq!(lines, ["building", "halfway", "done"]);
}

#[tokio::test]
#[serial(claude_code)]
async fn retiring_claude_code_stops_its_shells_instead_of_orphaning_them() {
    let fixture = Fixture::new("shell-retire");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    // Another session needs its own process, so this one is retired.
    let UiCommand::StartTurn(mut other) = payload(fixture.root.path(), 1, Vec::new()) else {
        unreachable!()
    };
    other.session_id = "other-session".into();
    handle.send(UiCommand::StartTurn(other));
    let mut cleared = false;
    loop {
        match output(&mut handle).await {
            EngineOutput::Event(EngineEvent::NativeProcesses { processes }) => {
                cleared = processes.is_empty()
            }
            EngineOutput::Event(EngineEvent::NativeSessionState { active: false, .. }) => break,
            _ => {}
        }
    }
    assert!(cleared);
    assert!(fixture
        .calls()
        .iter()
        .any(|call| call["request"] == json!({"subtype":"stop_task", "task_id":"shell-task"})));
}

#[tokio::test]
#[serial(claude_code)]
async fn shutting_the_engine_down_stops_claude_code_shells_before_it_returns() {
    let fixture = Fixture::new("shell-retire");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let mut history = Vec::new();
    finish(&mut handle, &mut history).await;
    handle.shutdown().await;
    assert!(fixture
        .calls()
        .iter()
        .any(|call| call["request"] == json!({"subtype":"stop_task", "task_id":"shell-task"})));
}

/// Every event of a turn up to its completion.
async fn events_until_complete(handle: &mut crate::EngineHandle) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    loop {
        match output(handle).await {
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                ..
            })) => return events,
            EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnError {
                message,
                ..
            })) => panic!("{message}"),
            EngineOutput::Event(event) => events.push(event),
            _ => {}
        }
    }
}

#[tokio::test]
#[serial(claude_code)]
async fn a_request_reports_its_speed_once_before_the_prompts_result() {
    let fixture = Fixture::new("text");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let events = events_until_complete(&mut handle).await;
    let speeds: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::RequestSpeed { tokens_per_sec } => Some(Some(*tokens_per_sec)),
            EngineEvent::Turn(TurnEvent::TokenUsage(call)) => Some(call.tokens_per_sec),
            _ => None,
        })
        .collect();
    // The fixture's 8 tokens took at least its 100ms wait.
    assert!(
        matches!(speeds[..], [Some(speed), None] if speed > 0.0 && speed <= 80.0),
        "{speeds:?}"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn claude_codes_compaction_is_reported_and_resets_the_context_reading() {
    let fixture = Fixture::new("compact");
    let mut handle = fixture.handle();
    handle.send(payload(fixture.root.path(), 1, Vec::new()));
    let events = events_until_complete(&mut handle).await;
    let compaction: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Turn(TurnEvent::Compaction { state }) => Some(state.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        compaction,
        [
            protocol::CompactionState::Started,
            protocol::CompactionState::Finished {
                before_tokens: Some(27445),
                after_tokens: Some(1192),
            },
        ]
    );
    let notes: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            protocol::EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. }) => {
                Some(delta.items.clone())
            }
            _ => None,
        })
        .flatten()
        .filter(|item| item.note_kind() == Some(protocol::HistoryNoteKind::Compaction))
        .collect();
    assert_eq!(
        notes,
        [HistoryItem::note(protocol::HistoryNote::compaction(
            Some(27445),
            Some(1192)
        ))],
        "the compaction is recorded in the history where it happened"
    );
    let readings: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::ContextTokens { tokens } => Some(*tokens),
            _ => None,
        })
        .collect();
    assert_eq!(
        readings,
        [1192, 1234],
        "the boundary's estimate shows at once, then Claude Code's count"
    );
    let result_context = events.iter().rev().find_map(|event| match event {
        protocol::EngineEvent::Turn(TurnEvent::TokenUsage(call)) => Some(call.usage.context_tokens),
        _ => None,
    });
    assert_eq!(
        result_context,
        Some(Some(1234)),
        "the turn's result keeps the latest reading"
    );
}

#[tokio::test]
#[serial(claude_code)]
async fn notes_wait_for_claude_codes_compaction_however_it_ends() {
    use protocol::CompactionState;
    let is_message = |note: &protocol::HistoryNote| {
        matches!(note, protocol::HistoryNote::Delivery {
            event: protocol::DeliveryEvent::AgentMessage { from },
            ..
        } if from == "worker")
    };
    for (scenario, end) in [
        (
            "compact",
            CompactionState::Finished {
                before_tokens: Some(27445),
                after_tokens: Some(1192),
            },
        ),
        (
            "compact-failed",
            CompactionState::Failed {
                message: Some("Could not compact.".into()),
            },
        ),
        ("compact-stopped", CompactionState::Stopped),
    ] {
        let fixture = Fixture::new(scenario);
        let mut handle = fixture.handle();
        handle.send(payload(fixture.root.path(), 1, Vec::new()));
        let events = events_until_complete(&mut handle).await;
        let compaction: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::Turn(TurnEvent::Compaction { state }) => Some(state.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(compaction, [CompactionState::Started, end], "{scenario}");
        let started = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    EngineEvent::Turn(TurnEvent::Compaction {
                        state: CompactionState::Started
                    })
                )
            })
            .unwrap();
        let held = events
            .iter()
            .position(|event| {
                matches!(event, EngineEvent::NativeHeldNotes { notes }
                    if notes.iter().any(is_message))
            })
            .unwrap_or_else(|| panic!("{scenario}: the message waits for the compaction"));
        let joined = events
            .iter()
            .position(|event| {
                matches!(event, protocol::EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })
                    if delta.items.iter().any(|item| item.as_note().is_some_and(is_message)))
            })
            .unwrap_or_else(|| panic!("{scenario}: the message joins once it ends"));
        assert!(started < held && held < joined, "{scenario}");
    }
}
