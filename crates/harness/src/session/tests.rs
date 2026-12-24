use super::*;
use crate::session_host::SessionFrontend;
use protocol::UiCommand;
use smelt_core::runtime::Core;
use smelt_core::{config, FrontendKind, RuntimeState, StartupOverrides};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedReceiver;

pub(crate) fn runtime_state(tool_calling: bool) -> RuntimeState {
    let config = config::Config {
        providers: vec![config::ProviderConfig {
            name: Some("test".into()),
            provider_type: Some("openai".into()),
            api_base: Some("http://example.invalid".into()),
            api_key_env: None,
            models: vec![protocol::ModelConfig {
                name: Some("test-model".into()),
                tool_calling: Some(tool_calling),
                ..Default::default()
            }],
            agent: None,
        }],
        ..Default::default()
    };
    let models = config.resolve_models();
    smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
        config: &config,
        startup: &StartupOverrides::default(),
        available_models: &models,
        registered_modes: &[],
        selections: &smelt_core::RuntimeSelections::default(),
        previous: None,
    })
    .unwrap()
}

/// A runtime without the bundled plugins, so the compact plugin is off.
pub(crate) fn bare_lua() -> smelt_core::lua::LuaRuntime {
    let services = smelt_core::lua::SessionServices::for_frontend(FrontendKind::Headless);
    #[allow(clippy::arc_with_non_send_sync)]
    let lua = smelt_core::lua::LuaRuntime::with_shared(Arc::new(smelt_core::lua::LuaShared::new(
        &services,
    )));
    lua.shared()
        .disabled_modules
        .lock()
        .unwrap()
        .insert("smelt.plugins.compact".into());
    lua
}

fn lua_with_probe_tools() -> smelt_core::lua::LuaRuntime {
    let lua = bare_lua();
    lua.lua
        .load(
            r#"
            smelt.tools.register({
                name = "headless_probe",
                description = "test tool",
                parameters = { type = "object", properties = {} },
                execute = function(args) return "ok" end,
            })
            smelt.tools.register({
                name = "ui_only_probe",
                description = "ui only",
                parameters = { type = "object", properties = {} },
                headless = false,
                execute = function(args) return "ok" end,
            })
            "#,
        )
        .exec()
        .unwrap();
    lua
}

fn test_core(
    config: RuntimeState,
    engine: engine::EngineHandle,
    shared: &smelt_core::lua::LuaShared,
) -> Core {
    let env = Arc::new(smelt_core::env::RuntimeEnv::snapshot());
    Core::new(
        config,
        engine,
        Arc::new(protocol::clock::RealClock),
        Arc::clone(&env),
        smelt_core::CoreOptions::new(
            shared,
            smelt_worktree::project_context(&env.cwd(), None),
            smelt_core::prompt_inputs::PromptInputs::for_runtime(&env),
        ),
    )
}

/// A session, its first client, and the engine side of it.
pub(crate) struct Fixture {
    pub session: Session,
    pub handle: SessionHandle,
    pub events: SessionEvents,
    pub engine: UnboundedReceiver<UiCommand>,
    pub engine_out: engine::EngineOutputInjector,
}

pub(crate) fn fixture(
    config: RuntimeState,
    lua: smelt_core::lua::LuaRuntime,
    persistence: SessionPersistence,
    store: Option<&std::path::Path>,
) -> Fixture {
    let (engine, commands, engine_out) = engine::EngineHandle::for_test();
    let mut core = test_core(config, engine, lua.shared());
    if let Some(root) = store {
        core.sessions = smelt_session::SessionStorage::new(root.to_path_buf());
    }
    let (session, handle, events) = Session::new(core, lua, persistence);
    Fixture {
        session,
        handle,
        events,
        engine: commands,
        engine_out,
    }
}

fn ephemeral(tool_calling: bool) -> Fixture {
    let lua = if tool_calling {
        lua_with_probe_tools()
    } else {
        bare_lua()
    };
    fixture(
        runtime_state(tool_calling),
        lua,
        SessionPersistence::ephemeral().unwrap(),
        None,
    )
}

/// A session saving to a store under `root`.
pub(crate) fn saving(root: &std::path::Path) -> Fixture {
    fixture(
        runtime_state(false),
        bare_lua(),
        SessionPersistence::Persistent,
        Some(root),
    )
}

/// Answers one turn with `reply`, returning the history the turn started from.
pub(crate) async fn answer_turn(
    engine: &mut UnboundedReceiver<UiCommand>,
    engine_out: &engine::EngineOutputInjector,
    prompt: &str,
    reply: &str,
) -> Vec<protocol::HistoryItem> {
    let payload = loop {
        match engine.recv().await {
            Some(UiCommand::StartTurn(payload)) => break payload,
            Some(_) => {}
            None => panic!("expected StartTurn"),
        }
    };
    let history = payload
        .history
        .items()
        .expect("history items")
        .items
        .clone();
    let first_index = history.len();
    engine_out
        .send(EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id: payload.turn_id,
            delta: protocol::HistoryDelta::new(
                first_index,
                vec![
                    protocol::HistoryItem::user(Content::text(prompt)),
                    protocol::HistoryItem::assistant(protocol::AssistantStep::terminal(
                        Some(Content::text(reply)),
                        None,
                        Vec::new(),
                    )),
                ],
            ),
        }))
        .unwrap();
    engine_out
        .send(EngineEvent::Turn(TurnEvent::TurnComplete {
            turn_id: payload.turn_id,
            history: None,
            meta: None,
        }))
        .unwrap();
    history
}

/// The events up to the end of the running turn, and how it ended.
async fn until_turn_end(events: &mut SessionEvents) -> (Vec<SessionEvent>, TurnEnd) {
    let mut seen = Vec::new();
    loop {
        match events.next().await.expect("the session ended mid-turn") {
            SessionEvent::TurnEnded(end) => return (seen, end),
            event => seen.push(event),
        }
    }
}

fn permission_request(request_id: u64, access: protocol::Access) -> EngineEvent {
    EngineEvent::RequestPermission {
        request_id,
        invocation_id: protocol::InvocationId::new(request_id),
        call_id: "call".into(),
        tool_name: "headless_probe".into(),
        provider: None,
        native: None,
        args: HashMap::new(),
        called_at_ms: 0,
        summary: Default::default(),
        access,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn child_output_is_reported_without_its_host_requests() {
    let mut session = ephemeral(false).session;
    let mut route = |event| {
        session.handle_control_event(&EngineEvent::AgentOutput {
            session_id: "session".into(),
            agent_id: "child".into(),
            generation: 1,
            event: Box::new(event),
        })
    };

    let text = TurnEvent::TextDelta {
        delta: "hello".into(),
    };
    assert!(route(text.into()) == Route::Report);
    assert!(route(permission_request(1, protocol::Access::Read)) == Route::Internal);
}

#[tokio::test(flavor = "current_thread")]
async fn continuation_tokens_are_single_use_and_scoped_to_the_conversation() {
    let mut session = ephemeral(false).session;
    let token = session.turns().offer_continuation();
    assert_eq!(session.engine_state().continuation_token, Some(token));
    assert!(!session.turns().consume_continuation(token + 1));
    assert!(session.turns().consume_continuation(token));
    assert!(!session.turns().consume_continuation(token));
    let old = session.turns().offer_continuation();
    session.open(Open::New).await.unwrap();
    assert_eq!(session.turns().cancel_generation(), 1);
    session.turns().offer_continuation();
    assert!(!session.turns().consume_continuation(old));
    session.turns().invalidate_callbacks();
    assert_eq!(session.turns().cancel_generation(), 2);
    assert!(session.engine_state().continuation_token.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn ephemeral_session_artifacts_are_writable_at_read_access() {
    let fixture = ephemeral(false);
    let plan = fixture.session.artifact_dir().join("plan.md");
    let rules = fixture.session.core.permissions.rules(Vec::new());
    assert_eq!(
        rules.need(&plan, smelt_core::permissions::Intent::Write),
        Some(protocol::Access::Read)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_policy_settles_approvals_it_decides_and_asks_the_client_otherwise() {
    let Fixture {
        mut session,
        mut events,
        mut engine,
        ..
    } = ephemeral(true);

    session.handle_control_event(&permission_request(7, protocol::Access::Read));
    assert!(matches!(
        engine.try_recv(),
        Ok(UiCommand::PermissionDecision { approved: true, .. })
    ));

    session.handle_control_event(&permission_request(8, protocol::Access::Write));
    assert!(engine.try_recv().is_err(), "the client decides this one");
    let Some(SessionEvent::Approval(request)) = events.next().await else {
        panic!("expected an approval request");
    };
    assert_eq!(request.request_id, 8);
    assert_eq!(request.tool_name, "headless_probe");

    for request_id in [99, 8, 8] {
        session.answer_approval(
            request_id,
            Approval {
                choice: ApprovalChoice::No,
                message: None,
            },
        );
    }
    assert!(matches!(
        engine.try_recv(),
        Ok(UiCommand::PermissionDecision {
            request_id: 8,
            approved: false,
            ..
        })
    ));
    assert!(
        engine.try_recv().is_err(),
        "only pending approvals can be answered"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_approval_for_the_session_lets_later_calls_run_without_asking() {
    let Fixture {
        mut session,
        mut events,
        mut engine,
        ..
    } = ephemeral(true);

    session.handle_control_event(&permission_request(1, protocol::Access::Write));
    let Some(SessionEvent::Approval(request)) = events.next().await else {
        panic!("expected an approval request");
    };
    session.accept(Command::Answer {
        request_id: request.request_id,
        approval: Approval {
            choice: ApprovalChoice::Session,
            message: None,
        },
    });
    assert!(matches!(
        engine.try_recv(),
        Ok(UiCommand::PermissionDecision {
            request_id: 1,
            approved: true,
            ..
        })
    ));

    session.handle_control_event(&permission_request(2, protocol::Access::Write));
    assert!(matches!(
        engine.try_recv(),
        Ok(UiCommand::PermissionDecision {
            request_id: 2,
            approved: true,
            ..
        })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn a_client_that_attaches_is_asked_what_the_previous_one_left_unanswered() {
    let Fixture {
        mut session,
        events,
        ..
    } = ephemeral(true);
    session.handle_control_event(&permission_request(3, protocol::Access::Write));

    drop(events);
    let (attached, mut events) = tokio::sync::mpsc::unbounded_channel();
    session.accept(Command::Attach(attached));

    let Some(SessionEvent::Approval(request)) = events.recv().await else {
        panic!("expected the waiting approval request");
    };
    assert_eq!(request.request_id, 3);
}

#[tokio::test(flavor = "current_thread")]
async fn headless_notebook_preparation_retains_preview_and_rejects_newer_read() {
    let Fixture {
        mut session,
        engine: mut commands,
        ..
    } = ephemeral(true);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("prepared.ipynb");
    let raw = serde_json::json!({ "nbformat": 4, "nbformat_minor": 5, "metadata": {},
        "cells": [{ "cell_type": "code", "id": "cell", "metadata": {},
            "source": ["PROBE_OLD\n"], "execution_count": null, "outputs": [] }] })
    .to_string();
    std::fs::write(&path, &raw).unwrap();
    let path = path.to_str().unwrap();
    let revision = smelt_tools::workspace::Workspace::metadata(
        session.core.workspace.as_ref(),
        std::path::Path::new(path),
    )
    .unwrap()
    .revision;
    session
        .core
        .files
        .record_read(path, raw.clone(), (0, 1), revision);
    let lua = &session.lua;
    lua.lua
        .load(include_str!(
            "../../../../runtime/lua/smelt/plugins/notebook.lua"
        ))
        .set_environment(smelt_core::lua::module::bundled_chunk_environment(&lua.lua).unwrap())
        .exec()
        .unwrap();
    let args = HashMap::from([
        ("notebook_path".into(), serde_json::json!(path)),
        ("cell_number".into(), serde_json::json!(0)),
        ("new_source".into(), serde_json::json!("PROBE_NEW\n")),
    ]);
    let invocation = protocol::InvocationId::new(91);
    crate::session_host::tools::evaluate(
        &mut session,
        91,
        invocation,
        "edit_notebook".into(),
        args.clone(),
        protocol::AgentMode::default(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        session.drive_lua();
        if let Ok(UiCommand::ToolEvaluationResponse { evaluation, .. }) = commands.try_recv() {
            assert!(
                evaluation.metadata.preflight_error.is_none(),
                "{:?}",
                evaluation.metadata
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "notebook preparation stalled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let updated = raw.replace("PROBE_OLD", "EXTERNAL_CHANGE");
    std::fs::write(path, &updated).unwrap();
    let updated_revision = session
        .core
        .workspace
        .metadata(std::path::Path::new(path))
        .unwrap()
        .revision;
    session
        .core
        .files
        .record_read(path, updated.clone(), (0, 1), updated_revision);
    let preview = session
        .lua
        .tool_preview_output("edit_notebook", &args, Some(invocation))
        .unwrap();
    assert!(preview
        .content_fields
        .iter()
        .any(|field| field.name == "old_source" && field.content.contains("PROBE_OLD")));
    crate::session_host::tools::dispatch(
        &mut session,
        92,
        invocation,
        "notebook-call".into(),
        "edit_notebook".into(),
        args.clone(),
    );
    loop {
        session.drive_lua();
        if let Ok(UiCommand::ToolResult {
            outcome: protocol::ToolOutcome {
                content, is_error, ..
            },
            ..
        }) = commands.try_recv()
        {
            assert!(is_error);
            assert!(
                content.contains("changed since edit preparation"),
                "{content}"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "notebook execution stalled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), updated);
    assert!(session
        .lua
        .tool_preview_output("edit_notebook", &args, Some(invocation))
        .is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn native_changes_do_not_need_registered_commands() {
    let Fixture {
        session,
        handle,
        events: _events,
        engine: _engine,
        engine_out: _out,
    } = ephemeral(false);
    let dir = tempfile::tempdir().unwrap();
    let client = async move {
        handle.set_model("test/test-model").await.unwrap();
        assert!(handle.set_model("missing").await.is_err());
        handle
            .set_reasoning(protocol::ReasoningEffort::Off)
            .await
            .unwrap();
        handle.set_fast_mode(false).await.unwrap();
        assert!(handle
            .set_mode(protocol::AgentMode::parse("missing").unwrap())
            .await
            .is_err());
        handle
            .grant_directory(dir.path(), smelt_core::permissions::DirectoryAccess::Read)
            .await
            .unwrap();
        handle.revoke_directory(dir.path()).await.unwrap();
        assert!(handle.revoke_directory(dir.path()).await.is_err());
        handle.attach_project(dir.path()).await.unwrap();
        handle.detach_project(dir.path()).await.unwrap();
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_receives_initial_and_updated_inference_settings() {
    let mut config = runtime_state(false);
    config.active_model_mut().unwrap().config.max_tokens = Some(3210);
    let mut second = config.available_models[0].clone();
    second.key = "test/second".into();
    second.model_name = "second".into();
    config.available_models.push(second);
    config.settings.cache_ttl_long = true;
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = fixture(
        config,
        bare_lua(),
        SessionPersistence::ephemeral().unwrap(),
        None,
    );

    let client = async move {
        handle.send(Content::text("hello"));
        let Some(UiCommand::StartTurn(payload)) = engine.recv().await else {
            panic!("expected StartTurn");
        };
        assert_eq!(payload.model_target.model, "test-model");
        assert_eq!(payload.model_target.api_base, "http://example.invalid");
        assert_eq!(payload.model_target.provider_type, "openai");
        assert_eq!(payload.model_target.config.max_tokens, Some(3210));
        assert_eq!(payload.model_target.config.tool_calling, Some(false));
        assert!(payload.request_config.cache_ttl_long);

        handle.set_model("second").await.unwrap();
        assert!(
            matches!(engine.try_recv(), Ok(UiCommand::SetTurnModel { target, .. }) if target.model == "second")
        );
        // Ignore the settings reconciled with the new model.
        while engine.try_recv().is_ok() {}
        handle
            .set_reasoning(protocol::ReasoningEffort::Off)
            .await
            .unwrap();
        assert!(matches!(
            engine.try_recv(),
            Ok(UiCommand::SetReasoningEffort {
                effort: protocol::ReasoningEffort::Off
            })
        ));
        handle.set_fast_mode(false).await.unwrap();
        assert!(matches!(
            engine.try_recv(),
            Ok(UiCommand::SetFastMode { enabled: false })
        ));
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: payload.turn_id,
                history: None,
                meta: None,
            }))
            .unwrap();
        let (_, end) = until_turn_end(&mut events).await;
        assert_eq!(end, TurnEnd::Complete);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn steering_commits_only_the_active_turn_and_ignores_old_failures() {
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = ephemeral(false);
    let client = async move {
        handle.send(Content::text("previous"));
        answer_turn(&mut engine, &engine_out, "previous", "done").await;
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
        handle.open(Open::New).await.unwrap();
        handle.cancel();
        handle.send(Content::text("start"));
        let Some(UiCommand::StartTurn(payload)) = engine.recv().await else {
            panic!("expected start")
        };
        let turn_id = payload.turn_id;
        assert!(turn_id > 1, "the previous session used id 1");
        let first = payload.history.items().unwrap().items.len();
        let input = Content::text("steer");
        handle.steer(input.clone());
        let Some(UiCommand::Steer { id, .. }) = engine.recv().await else {
            panic!("expected the steer")
        };
        engine_out
            .send(EngineEvent::TurnPreparationError {
                session_id: "previous".into(),
                turn_id,
                message: "stale".into(),
            })
            .unwrap();
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: 1,
                history: None,
                meta: None,
            }))
            .unwrap();
        let item = protocol::HistoryItem::user(input);
        engine_out
            .send(EngineEvent::Turn(TurnEvent::Steered {
                turn_id,
                ids: vec![id],
                delta: protocol::HistoryDelta::new(first, vec![item.clone()]),
            }))
            .unwrap();
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            }))
            .unwrap();
        let (seen, end) = until_turn_end(&mut events).await;
        assert_eq!(end, TurnEnd::Complete);
        assert_eq!(seen.len(), 2);
        assert_eq!(handle.history().await.unwrap().last(), Some(&item));
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn a_native_session_failure_does_not_end_the_next_prompt() {
    let Fixture {
        session,
        handle,
        mut engine,
        engine_out,
        mut events,
    } = ephemeral(false);
    let client = async move {
        let id = handle.info().await.unwrap().id;
        engine_out
            .send(EngineEvent::NativeSessionState {
                session_id: id.clone(),
                active: true,
                working: false,
            })
            .unwrap();
        engine_out
            .send(EngineEvent::NativeSessionEvent {
                session_id: id,
                event: Box::new(EngineEvent::Turn(TurnEvent::TurnError {
                    message: "background failed".into(),
                    kind: None,
                    retry_at_ms: None,
                })),
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = events.next().await {
                if let SessionEvent::Notice {
                    kind: MessageKind::Error,
                    body,
                } = event
                {
                    assert_eq!(body, "background failed");
                    return;
                }
            }
            panic!("session closed before the background report");
        })
        .await
        .expect("the client should not have to send another prompt");
        handle.send(Content::text("next"));
        answer_turn(&mut engine, &engine_out, "next", "ok").await;
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_during_file_preparation_never_submits_to_the_engine() {
    let Fixture {
        session,
        handle,
        mut engine,
        mut events,
        engine_out,
    } = ephemeral(false);
    let client = async move {
        let receipt = handle.send(Prompt::Typed("inspect @missing.txt".into()));
        assert!(receipt.cancel());
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Cancelled);
        assert!(matches!(
            receipt.state(),
            smelt_core::host::SubmissionState::Withdrawn
        ));
        assert!(engine.try_recv().is_err());
        handle.send(Content::text("next"));
        answer_turn(&mut engine, &engine_out, "next", "ok").await;
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
        handle.close().await.unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.run(), client)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_dispatch_reports_the_failure_without_a_turn_id() {
    let Fixture {
        session,
        handle,
        engine,
        mut events,
        ..
    } = ephemeral(false);
    drop(engine);
    let client = async move {
        assert!(handle
            .ask("private")
            .await
            .unwrap_err()
            .contains("engine disconnected"));
        let receipt = handle.send(Content::text("hello"));
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::NotStarted);
        assert!(matches!(
            receipt.state(),
            smelt_core::host::SubmissionState::Failed { .. }
        ));
        let error = receipt.wait().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "engine stopped before accepting the request"
        );
        assert!(error.details().is_none());
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_fails_when_the_engine_disconnects() {
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        ..
    } = ephemeral(false);

    let client = async move {
        handle.send(Content::text("hello"));
        assert!(matches!(engine.recv().await, Some(UiCommand::StartTurn(_))));
        drop(engine);
        let (seen, end) = until_turn_end(&mut events).await;
        assert!(matches!(end, TurnEnd::Errored { .. }));
        assert!(seen.iter().any(|event| matches!(
            event,
            SessionEvent::Output(EngineEvent::Turn(TurnEvent::TurnError { message, .. }))
                if message.contains("engine disconnected")
        )));
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.run(), client)
    })
    .await
    .expect("the turn should not hang after the engine disconnects");
}

#[test]
fn skill_audience_matches_the_skill_index() {
    let mut lua = bare_lua();
    lua.load_host_autoload();
    let (engine, _, _) = engine::EngineHandle::for_test();
    let mut core = test_core(runtime_state(true), engine, lua.shared());
    let visible = |core: &Core| {
        crate::session_host::prompt::project_context(core, &lua, protocol::Audience::HEADLESS)
            .tools
            .iter()
            .any(|tool| tool.name == "load_skill")
    };
    assert!(!visible(&core));
    core.skills = Some(core.prompt_inputs.skill_loader_for_cwd(&core.env.cwd()));
    assert!(visible(&core));
}

#[test]
fn tool_defs_hold_the_registry_and_filter_by_visibility() {
    let registry = ephemeral(true).session.project_context().tools;
    assert!(registry
        .iter()
        .any(|tool| tool.name == "headless_probe" && tool.headless));
    assert!(registry
        .iter()
        .any(|tool| tool.name == "ui_only_probe" && !tool.headless));
    let available: Vec<_> = registry
        .iter()
        .filter(|tool| protocol::Audience::HEADLESS.includes(tool))
        .collect();
    assert!(available.iter().any(|tool| tool.name == "headless_probe"));
    assert!(!available.iter().any(|tool| tool.name == "ui_only_probe"));
}

#[test]
fn ui_only_tools_are_denied_at_evaluation() {
    let Fixture {
        mut session,
        mut engine,
        ..
    } = ephemeral(true);
    crate::session_host::tools::evaluate(
        &mut session,
        7,
        protocol::InvocationId::new(7),
        "ui_only_probe".into(),
        HashMap::new(),
        protocol::AgentMode::default(),
    );

    match engine.try_recv().unwrap() {
        UiCommand::ToolEvaluationResponse {
            request_id,
            evaluation,
        } => {
            assert_eq!(request_id, 7);
            assert_eq!(evaluation.decision, protocol::Decision::Deny);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn ui_only_tools_are_rejected_at_dispatch() {
    let Fixture {
        mut session,
        mut engine,
        ..
    } = ephemeral(true);
    crate::session_host::tools::dispatch(
        &mut session,
        7,
        protocol::InvocationId::new(1),
        "call-1".into(),
        "ui_only_probe".into(),
        HashMap::new(),
    );

    match engine.try_recv().unwrap() {
        UiCommand::ToolResult {
            request_id,
            call_id,
            outcome: protocol::ToolOutcome {
                content, is_error, ..
            },
            ..
        } => {
            assert_eq!(request_id, 7);
            assert_eq!(call_id, "call-1");
            assert!(is_error);
            assert!(content.contains("not available without a terminal"));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

/// `smelt.tools.call` gives a running Lua tool the result of an MCP tool, an
/// error for an unknown one, and cancels the call on the server with the tool.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_lua_tool_calls_mcp_tools() {
    let log = tempfile::NamedTempFile::new().unwrap();
    // Answers the handshake and the first call, then records what follows.
    let script = format!(
        r#"
        read -r _; printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"sh","version":"1"}}}}}}'
        read -r _
        read -r _; printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"tools":[{{"name":"echo","inputSchema":{{"type":"object"}}}}]}}}}'
        read -r call; printf '%s\n' "$call" >> '{log}'
        printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"content":[{{"type":"text","text":"echoed"}}]}}}}'
        cat >> '{log}'
        "#,
        log = log.path().display()
    );
    let servers = HashMap::from([(
        "sh".into(),
        smelt_mcp::McpServerConfig {
            description: String::new(),
            enabled: true,
            timeout: 30_000,
            transport: smelt_mcp::McpTransportConfig::Local {
                command: vec!["sh".into(), "-c".into(), script],
                env: HashMap::new(),
            },
        },
    )]);
    let lua = bare_lua();
    lua.lua
        .load(
            r#"
            smelt.tools.register({
                name = "caller",
                description = "calls another tool",
                parameters = { type = "object", properties = {} },
                execute = function(args, ctx)
                    local result = smelt.tools.call(args.tool, { text = "hi" })
                    return { content = "done", metadata = { result = result } }
                end,
            })
            "#,
        )
        .exec()
        .unwrap();
    let Fixture {
        mut session,
        handle,
        mut engine,
        engine_out,
        ..
    } = fixture(
        runtime_state(true),
        lua,
        SessionPersistence::ephemeral().unwrap(),
        None,
    );
    let cwd = std::env::current_dir().unwrap();
    session.core.mcp = Some(smelt_mcp::McpManager::start(&servers, &cwd).await);
    let logged = |expected: &'static str| {
        let path = log.path().to_owned();
        async move {
            while !std::fs::read_to_string(&path).unwrap().contains(expected) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    };

    let client = async move {
        handle.send(Content::text("go"));
        let Some(UiCommand::StartTurn(turn)) = engine.recv().await else {
            panic!("expected a turn")
        };
        let call = |id: u64, tool: &str| {
            engine_out
                .send(EngineEvent::ToolDispatch {
                    request_id: id,
                    invocation_id: protocol::InvocationId::new(id),
                    call_id: format!("call-{id}"),
                    tool_name: "caller".into(),
                    args: HashMap::from([("tool".into(), tool.into())]),
                })
                .unwrap();
        };
        let result = async |engine: &mut UnboundedReceiver<UiCommand>| loop {
            if let Some(UiCommand::ToolResult {
                outcome: protocol::ToolOutcome { metadata, .. },
                ..
            }) = engine.recv().await
            {
                return metadata.unwrap()["result"].take();
            }
        };
        call(1, "sh_echo");
        assert_eq!(
            result(&mut engine).await,
            serde_json::json!({"content": "echoed", "is_error": false})
        );
        logged(r#""arguments":{"text":"hi"}"#).await;

        call(2, "sh_missing");
        assert_eq!(
            result(&mut engine).await,
            serde_json::json!({"content": "tool not found: sh_missing", "is_error": true})
        );

        call(3, "sh_echo");
        logged(r#""id":3"#).await;
        engine_out
            .send(EngineEvent::ToolExecutionCancelled {
                turn_id: turn.turn_id,
                invocation_id: protocol::InvocationId::new(3),
            })
            .unwrap();
        logged("notifications/cancelled").await;
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: turn.turn_id,
                history: None,
                meta: None,
            }))
            .unwrap();
        handle.close().await.unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(session.run(), client)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn lua_submissions_run_without_ending_a_client_turn() {
    let Fixture {
        mut session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = ephemeral(false);
    let lua = session.lua.execution();
    session
        .lend(|| {
            lua.lua
                .load(
                    r#"
                    smelt.spawn(function()
                        answer = assert(smelt.sessions.current():submit("from a plugin"):wait()).text
                    end)
                    "#,
                )
                .exec()
        })
        .unwrap();
    let client = async move {
        answer_turn(&mut engine, &engine_out, "from a plugin", "done").await;
        handle.info().await.unwrap();
        handle.close().await.unwrap();
        while let Some(event) = events.next().await {
            assert!(!matches!(event, SessionEvent::TurnEnded(_)));
        }
    };
    tokio::join!(session.run(), client);
    let answer: String = lua.lua.globals().get("answer").unwrap();
    assert_eq!(answer, "done");
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_that_ends_early_leaves_queued_prompts_to_run() {
    let Fixture {
        session,
        handle,
        mut engine,
        engine_out,
        events: _events,
    } = ephemeral(false);
    let client = async move {
        let cancelled = handle.send(Content::text("cancelled"));
        let failed = handle.send(Content::text("failed"));
        let withdrawn = handle.send(Content::text("withdrawn"));
        let last = handle.send(Content::text("last"));
        let Some(UiCommand::StartTurn(payload)) = engine.recv().await else {
            panic!("expected the first turn")
        };
        assert!(withdrawn.cancel());
        assert!(cancelled.cancel());
        assert!(matches!(engine.recv().await, Some(UiCommand::Cancel)));
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: payload.turn_id,
                history: None,
                meta: Some(protocol::TurnMeta {
                    elapsed_ms: 0,
                    avg_tps: None,
                    display_tps: None,
                    interrupted: true,
                }),
            }))
            .unwrap();
        assert!(cancelled.wait().await.is_err());
        let Some(UiCommand::StartTurn(_)) = engine.recv().await else {
            panic!("expected the turn after the cancelled one")
        };
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnError {
                message: "refused".into(),
                kind: None,
                retry_at_ms: None,
            }))
            .unwrap();
        assert!(failed.wait().await.is_err());
        answer_turn(&mut engine, &engine_out, "last", "done").await;
        assert_eq!(last.wait().await.unwrap().text.as_deref(), Some("done"));
        assert!(withdrawn.wait().await.is_err());
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn lua_turn_events_fire_in_order() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        mut session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let lua = session.lua.execution();
    session
        .lend(|| {
            lua.lua
                .load(
                    r#"
                    seen = {}
                    smelt.events.on({ "turn_start", "turn_complete", "turn_end" }, function(_, name)
                        table.insert(seen, name)
                    end)
                    "#,
                )
                .exec()
        })
        .unwrap();

    let client = async move {
        handle.send(Content::text("hello"));
        answer_turn(&mut engine, &engine_out, "hello", "hi").await;
        let (_, end) = until_turn_end(&mut events).await;
        assert_eq!(end, TurnEnd::Complete);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);

    let seen: Vec<String> = lua.lua.globals().get("seen").unwrap();
    assert_eq!(seen, ["turn_start", "turn_complete", "turn_end"]);
}

#[tokio::test(flavor = "current_thread")]
async fn an_interrupted_turn_keeps_the_history_it_reports_on_completion() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let reported = vec![protocol::HistoryItem::user(Content::text("hello"))];

    let client = async move {
        handle.send(Content::text("hello"));
        let Some(UiCommand::StartTurn(payload)) = engine.recv().await else {
            panic!("expected StartTurn");
        };
        let first_index = payload.history.items().expect("history items").items.len();
        handle.cancel();
        handle.cancel();
        handle.info().await.unwrap();
        assert!(matches!(engine.try_recv(), Ok(UiCommand::Cancel)));
        assert!(engine.try_recv().is_err(), "a turn is cancelled once");
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: payload.turn_id,
                history: Some(protocol::HistoryDelta::new(first_index, reported.clone())),
                meta: Some(protocol::TurnMeta {
                    elapsed_ms: 0,
                    avg_tps: None,
                    display_tps: None,
                    interrupted: true,
                }),
            }))
            .unwrap();
        let (_, end) = until_turn_end(&mut events).await;
        assert_eq!(end, TurnEnd::Cancelled);
        assert_eq!(handle.history().await.unwrap()[first_index..], reported[..]);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn observers_share_turns_but_not_private_questions_or_primary_events() {
    use smelt_control::Event;
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let client = async {
        let mut first = handle.observe().await.unwrap();
        let mut second = handle.observe().await.unwrap();
        let snapshot = handle.snapshot().await.unwrap();
        assert!(snapshot.report.control.is_none());
        assert_eq!(snapshot.report.session.id, handle.info().await.unwrap().id);
        let receipt = handle.send(Content::text("prompt"));
        let later = handle.send(Content::text("later"));
        let Some(Event::Started { turn }) = first.next().await else {
            panic!("expected the accepted turn")
        };
        let live = handle.snapshot().await.unwrap();
        assert_eq!(live.report.activity.queued, 1);
        assert!(later.cancel());
        assert!(later.wait().await.is_err());
        assert!(matches!(
            later.state(),
            smelt_control::SubmissionState::Withdrawn
        ));
        answer_turn(&mut engine, &engine_out, "prompt", "public").await;
        let answer = receipt.wait().await.unwrap();
        assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
        assert_eq!(turn, answer.turn);
        assert_eq!(live.report.activity.turn, Some(answer.turn));
        let history = handle.history().await.unwrap();
        let report = handle.snapshot().await.unwrap().report;
        assert_eq!(
            report.reason,
            Some(smelt_control::public_status::PublicReason::TurnComplete)
        );
        let settled = report.activity;
        assert_eq!(settled.turn, None);
        assert_eq!(settled.queued, 0);
        assert_eq!(settled.history_count, history.len());
        let record = handle.turn(answer.turn).await.unwrap();
        assert_eq!(record.text, answer.text);
        assert_eq!(settled.last_finished_turn, Some(answer.turn));
        assert_eq!(
            settled.last_finished_at_ms,
            Some(record.summary.finished_at_ms)
        );
        assert_eq!(handle.turns(0, 1).await.unwrap().turns, [record.summary]);
        let respond = async {
            let Some(UiCommand::EngineAsk(task)) = engine.recv().await else {
                panic!("expected private question")
            };
            let protocol::AskTask {
                id,
                inherited: Some(prefix),
                messages,
                reply: protocol::AskReply::Text,
                stream: false,
                ..
            } = *task
            else {
                panic!("expected a plain question about the session")
            };
            assert_eq!(prefix.items, history);
            assert_eq!(
                messages,
                [protocol::Message::user(Content::text("private"))]
            );
            engine_out
                .send(EngineEvent::EngineAskResponse {
                    id,
                    message: Some(protocol::Message::assistant(
                        Some(Content::text("secret")),
                        None,
                        None,
                    )),
                    error: None,
                })
                .unwrap();
        };
        let (reply, ()) = tokio::join!(handle.ask("private"), respond);
        assert_eq!(reply.unwrap(), "secret");
        assert_eq!(handle.history().await.unwrap(), history);
        let switch = async {
            assert!(matches!(engine.recv().await, Some(UiCommand::EngineAsk(_))));
            handle.open(Open::New).await.unwrap();
        };
        let (reply, ()) = tokio::join!(handle.ask("still pending"), switch);
        assert!(reply.unwrap_err().contains("session changed"));
        assert!(handle.turns(0, 1).await.unwrap().turns.is_empty());
        assert!(handle.turn(answer.turn).await.is_err());
        assert!(matches!(second.next().await, Some(Event::Started {turn}) if turn == answer.turn));
        for observer in [&mut first, &mut second] {
            assert!(
                matches!(observer.next().await, Some(Event::Ended(summary)) if summary == record.summary)
            );
            assert!(observer.next().await.is_none());
        }
        handle.close().await.unwrap();
        while let Some(event) = events.next().await {
            assert!(!matches!(
                event,
                SessionEvent::Output(EngineEvent::EngineAskResponse { .. })
            ));
        }
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_outlives_a_client_another_takes_over_between_turns() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        events: mut first,
        mut engine,
        engine_out,
    } = saving(root.path());

    let clients = async move {
        let receipt = handle.send(Content::text("one"));
        let queued = handle.send(Content::text("withdrawn"));
        assert!(queued.cancel());
        handle.info().await.unwrap();
        assert!(matches!(
            queued.state(),
            smelt_control::SubmissionState::Withdrawn
        ));
        answer_turn(&mut engine, &engine_out, "one", "1").await;
        assert_eq!(until_turn_end(&mut first).await.1, TurnEnd::Complete);

        // A second client takes over; the first hears nothing more.
        let mut second = handle.attach().await.unwrap();
        assert!(first.next().await.is_none());

        handle.send(Content::text("two"));
        assert!(!receipt.cancel());
        assert!(!queued.cancel());
        let history = answer_turn(&mut engine, &engine_out, "two", "2").await;
        assert_eq!(until_turn_end(&mut second).await.1, TurnEnd::Complete);
        assert_eq!(receipt.wait().await.unwrap().text.as_deref(), Some("1"));
        assert_eq!(history.len(), 3, "cwd note and the first turn");
        assert_eq!(handle.history().await.unwrap().len(), 5);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), clients);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_open_keeps_the_active_session_and_its_history() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let client = async move {
        let id = handle.info().await.unwrap().id;
        handle.send(Content::text("first"));
        answer_turn(&mut engine, &engine_out, "first", "one").await;
        until_turn_end(&mut events).await;
        let history = handle.history().await.unwrap();
        assert!(handle.open(Open::Resume("missing".into())).await.is_err());
        assert_eq!(handle.info().await.unwrap().id, id);
        assert_eq!(handle.open(Open::Resume(id.clone())).await.unwrap().id, id);
        handle.send(Content::text("second"));
        let sent = answer_turn(&mut engine, &engine_out, "second", "two").await;
        assert_eq!(sent, history);
        until_turn_end(&mut events).await;
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn session_access_survives_rewind_but_not_a_conversation_switch() {
    let mut session = ephemeral(false).session;
    session
        .apply_history(&protocol::HistoryDelta::new(
            0,
            vec![protocol::HistoryItem::user(Content::text("first"))],
        ))
        .unwrap();
    session
        .core
        .permissions
        .allow("probe", protocol::Access::Write);
    session
        .core
        .files
        .record_read("/file", "first".into(), (1, 1), 1);
    session.rewind(0).unwrap();
    assert!(session.open(Open::Resume("missing".into())).await.is_err());
    assert!(session
        .core
        .permissions
        .allowed("probe", protocol::Access::Write));
    assert!(session.core.files.has("/file"));
    session.open(Open::New).await.unwrap();
    assert!(!session
        .core
        .permissions
        .allowed("probe", protocol::Access::Write));
    assert!(!session.core.files.has("/file"));
}

#[tokio::test(flavor = "current_thread")]
async fn shell_streams_before_exit_and_cancels_when_the_caller_leaves() {
    use tokio::io::AsyncReadExt;
    let Fixture {
        session, handle, ..
    } = ephemeral(false);
    let client = async move {
        let (mut read, write) = tokio::io::duplex(16);
        {
            let shell = handle.shell("printf ready; exec sleep 60", write, tokio::io::sink());
            let mut bytes = [0; 5];
            tokio::select! {
                result = shell => panic!("unexpected exit: {result:?}"),
                result = read.read_exact(&mut bytes) => result.unwrap(),
            };
            assert_eq!(&bytes, b"ready");
        }
        assert_eq!(
            handle
                .shell("exit 3", tokio::io::sink(), tokio::io::sink())
                .await
                .unwrap(),
            Some(3)
        );
        handle.close().await.unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(session.run(), client)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn losing_the_last_handle_cancels_the_turn_and_discards_queued_prompts() {
    let Fixture {
        session,
        handle,
        mut engine,
        engine_out,
        ..
    } = ephemeral(false);
    let client = async move {
        handle.send(Content::text("first"));
        let Some(UiCommand::StartTurn(turn)) = engine.recv().await else {
            panic!("expected a turn")
        };
        handle.send(Content::text("second"));
        handle.info().await.unwrap();
        drop(handle);
        assert!(matches!(engine.recv().await, Some(UiCommand::Cancel)));
        engine_out
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: turn.turn_id,
                history: None,
                meta: None,
            }))
            .unwrap();
        while let Some(command) = engine.recv().await {
            assert!(!matches!(command, UiCommand::StartTurn(_)));
        }
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_reader_survives_open_and_retires_with_the_session_host() {
    let Fixture {
        session, handle, ..
    } = ephemeral(false);
    let shared = Arc::clone(session.lua.shared());
    let lua = session.lua.lua.clone();
    lua.load(
        r#"
        CLIENT = assert(smelt.rpc.start("cat", nil, {
            on_notification = function() RECEIVED = true end,
        }))
    "#,
    )
    .exec()
    .unwrap();
    let client = async {
        handle.open(Open::New).await.unwrap();
        lua.load(r#"assert(CLIENT:notify("ping"))"#).exec().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !lua.globals().get::<bool>("RECEIVED").unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the same reader must receive the echo in the new conversation");
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
    assert!(shared.children.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_ends_once_every_handle_is_gone() {
    let Fixture {
        session,
        handle,
        mut events,
        ..
    } = ephemeral(false);
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), session.run())
        .await
        .expect("the session should end without handles");
    assert!(events.next().await.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn rewinding_a_fork_keeps_the_source_and_persists_the_new_branch() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let client = async move {
        let source = handle.info().await.unwrap().id;
        assert!(handle.open(Open::Fork).await.is_err());
        for prompt in ["first", "second"] {
            handle.send(Content::text(prompt));
            answer_turn(&mut engine, &engine_out, prompt, "reply").await;
            assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
        }
        let original = handle.history().await.unwrap();
        let fork = handle.open(Open::Fork).await.unwrap().id;
        assert_ne!(source, fork);
        let index = original.len() - 2;
        assert!(handle.rewind(index + 1).await.is_err());
        assert_eq!(handle.history().await.unwrap(), original);
        handle.rewind(index).await.unwrap();
        assert_eq!(handle.history().await.unwrap(), original[..index]);
        handle.open(Open::Resume(source)).await.unwrap();
        assert_eq!(handle.history().await.unwrap(), original);
        handle.open(Open::Resume(fork)).await.unwrap();
        assert_eq!(handle.history().await.unwrap(), original[..index]);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn forks_and_resumed_sessions_keep_their_attached_projects() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        mut session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(&root.path().join("state"));
    let backend = root.path().canonicalize().unwrap().join("backend");
    std::fs::create_dir(&backend).unwrap();
    let attach = session
        .core
        .resolve_workspace_update(smelt_core::projects::WorkspaceChange::Attach, &backend)
        .unwrap();
    session.update_workspace(attach).unwrap();
    let client = async move {
        let mut attached = async |prompt: &str| {
            handle.send(Content::text(prompt));
            let history = answer_turn(&mut engine, &engine_out, prompt, "reply").await;
            assert_eq!(until_turn_end(&mut events).await.1, TurnEnd::Complete);
            let note = history
                .iter()
                .rev()
                .filter_map(protocol::HistoryItem::as_note)
                .find(|note| note.context_name() == Some(protocol::DEFAULT_CONTEXT_NOTE_NAME))
                .unwrap();
            note.text().contains(&backend.display().to_string())
        };
        let source = handle.info().await.unwrap().id;
        assert!(attached("first").await);
        handle.open(Open::Fork).await.unwrap();
        assert!(attached("in the fork").await);
        handle.open(Open::New).await.unwrap();
        assert!(!attached("in a new session").await);
        handle.open(Open::Resume(source)).await.unwrap();
        assert!(attached("resumed").await);
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}

#[tokio::test(flavor = "current_thread")]
async fn resume_restores_inference_choices_but_respects_launch_policy() {
    let root = tempfile::tempdir().unwrap();
    let make = || {
        let mut config = runtime_state(false);
        let mut second = config.available_models[0].clone();
        second.key = "test/second".into();
        second.model_name = "second".into();
        config.available_models.push(second);
        fixture(
            config,
            bare_lua(),
            SessionPersistence::Persistent,
            Some(root.path()),
        )
    };
    let Fixture {
        mut session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = make();
    session.core.config.mode = protocol::AgentMode::parse("write").unwrap();
    let first = async move {
        handle.set_model("second").await.unwrap();
        handle
            .set_reasoning(protocol::ReasoningEffort::High)
            .await
            .unwrap();
        handle.send(Content::text("first"));
        answer_turn(&mut engine, &engine_out, "first", "one").await;
        until_turn_end(&mut events).await;
        let id = handle.info().await.unwrap().id;
        handle.close().await.unwrap();
        id
    };
    let ((), id) = tokio::join!(session.run(), first);
    for explicit in [false, true] {
        let mut next = make();
        let core = &mut next.session.core;
        core.config.mode = protocol::AgentMode::read();
        if explicit {
            core.startup_overrides.model = Some("test/test-model".into());
            core.startup_overrides.reasoning_effort = Some(protocol::ReasoningEffort::Off);
        }
        let info = next.session.open(Open::Resume(id.clone())).await.unwrap();
        assert_eq!(info.mode, "read");
        let config = &next.session.core.config;
        assert_eq!(
            config.active_model().unwrap().key,
            if explicit {
                "test/test-model"
            } else {
                "test/second"
            }
        );
        assert_eq!(
            config.reasoning_effort,
            if explicit {
                protocol::ReasoningEffort::Off
            } else {
                protocol::ReasoningEffort::High
            }
        );
        next.session.close().await.unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_saved_session_continues_in_a_new_session() {
    let root = tempfile::tempdir().unwrap();
    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let first = async move {
        handle.send(Content::text("first"));
        answer_turn(&mut engine, &engine_out, "first", "one").await;
        until_turn_end(&mut events).await;
        let id = handle.info().await.unwrap().id;
        handle.close().await.unwrap();
        id
    };
    let ((), id) = tokio::join!(session.run(), first);

    let Fixture {
        session,
        handle,
        mut events,
        mut engine,
        engine_out,
    } = saving(root.path());
    let second = async move {
        let info = handle.open(Open::Resume(id.clone())).await.unwrap();
        assert_eq!(info.id, id);
        handle.send(Content::text("second"));
        let history = answer_turn(&mut engine, &engine_out, "second", "two").await;
        assert_eq!(history.len(), 3, "the first turn; the cwd is unchanged");
        until_turn_end(&mut events).await;
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), second);
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_that_does_not_stop_in_time_is_reported() {
    use smelt_core::actions::{Effect, Target, ACTION_TIMEOUT};
    let Fixture {
        mut session,
        handle,
        engine: _engine,
        engine_out: _engine_out,
        mut events,
    } = ephemeral(false);
    let now = std::time::Instant::now();
    let core = &mut session.core;
    let id = core
        .jobs
        .spawn_background("sleep 30", &Default::default(), &core.env.cwd(), now)
        .await
        .unwrap();
    let asked = now.checked_sub(ACTION_TIMEOUT).unwrap();
    core.actions.begin(Target::Process(id), Effect::Stop, asked);
    let client = async move {
        loop {
            if let Some(SessionEvent::Notice { body, .. }) = events.next().await {
                assert_eq!(body, "cannot stop the process: not done after 30s");
                break;
            }
        }
        handle.close().await.unwrap();
    };
    tokio::join!(session.run(), client);
}
