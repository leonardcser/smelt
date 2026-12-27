use super::*;
use engine::HostCall;
use protocol::Message;
use smelt_kernel::PreparedRequestMessages;
use tokio::sync::oneshot;

/// Sends a provider request to a hook that keeps its reply function, and
/// returns that function.
fn pending_prepare_reply(
    app: &mut TestApp,
    turn_id: u64,
) -> (mlua::Function, oneshot::Receiver<engine::RequestReply>) {
    app.session.lua.shared().hooks.prepare_request.clear();
    app.run_session_lua(
        "smelt.engine.on_prepare_request(function(_, reply) _G.pending_reply = reply end)",
    )
    .unwrap();
    let (reply, response) = oneshot::channel();
    app.dispatch_host_call(HostCall::PrepareRequest {
        turn_id,
        messages: PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    let callback = app.session.lua.lua.globals().get("pending_reply").unwrap();
    (callback, response)
}

#[test]
fn project_request_retries_results_when_cwd_is_renamed_during_preparation() {
    for stale_error in [false, true] {
        let environment = test_environment_guard();
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let original = root_path.join("original");
        let renamed = root_path.join("renamed");
        std::fs::create_dir(&original).unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut app = TestApp::builder()
            .with_cwd(&original)
            .build_with_test_environment_guard(&environment);
        app.start_turn(42);
        app.session.lua.shared().hooks.prepare_request.clear();
        let prepared = app
            .session
            .prepare_project(original.clone())
            .unwrap()
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .unwrap();
        let (reply, mut response) = oneshot::channel();
        app.session.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        let context = app.session.hold_project_context();
        std::fs::rename(&original, &renamed).unwrap();
        context
            .send(if stale_error {
                Err("stale missing cwd".into())
            } else {
                prepared
            })
            .unwrap();
        app.wait_for_project_context();
        assert!(matches!(
            response.try_recv().unwrap().decision,
            smelt_kernel::RequestDecision::Continue
        ));
        assert_eq!(app.session.core.env.cwd(), renamed);
    }
}

#[test]
fn project_request_reuses_workspace_inputs_until_they_change() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    app.session.lua.shared().hooks.prepare_request.clear();
    let request = |app: &mut TestApp| {
        let (reply, response) = oneshot::channel();
        app.session.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        let preparing = app.session.project_context_pending();
        app.wait_for_project_context();
        let mut response = response;
        assert!(matches!(
            response.try_recv().unwrap().decision,
            smelt_kernel::RequestDecision::Continue
        ));
        preparing
    };

    assert!(
        request(&mut app),
        "the first request prepares the workspace"
    );
    assert!(!request(&mut app), "an unchanged workspace is reused");

    let cwd = app.core_probe().env.cwd();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&cwd)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(request(&mut app), "a new repository is discovered again");
    assert!(
        app.session.core.projects.active().repository_key.is_some(),
        "the request installed the new repository"
    );
}

#[test]
fn project_request_does_not_recover_missing_workspace_from_unrelated_process_cwd() {
    let mut app = TestApp::builder().build();
    let cwd = app.core_probe().env.cwd();
    std::fs::remove_dir(&cwd).unwrap();
    app.start_turn(42);
    let (reply, mut response) = oneshot::channel();
    app.dispatch_host_call(HostCall::PrepareRequest {
        turn_id: 42,
        messages: PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    assert!(
        matches!(response.try_recv().unwrap().decision, smelt_kernel::RequestDecision::Abort(error)
        if error.contains("working directory unavailable"))
    );
    assert_eq!(app.core_probe().env.cwd(), cwd);
}

#[test]
fn retained_reply_callback_defers_without_scoped_host_access() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let lua = app.session.lua.lua.clone();
    let (callback, mut response) = pending_prepare_reply(&mut app, 42);
    let value = lua.create_table().unwrap();
    value.set("action", "continue").unwrap();

    callback.call::<()>(value).unwrap();

    assert!(matches!(
        response.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    smelt_harness::session::lua::scope(&mut app.session, || ());
    assert!(matches!(
        response.try_recv().expect("deferred reply").decision,
        smelt_kernel::RequestDecision::Continue
    ));
}

#[test]
fn malformed_request_reply_restores_owning_phase() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let lua = app.session.lua.lua.clone();
    let (callback, mut response) = pending_prepare_reply(&mut app, 42);
    let _compaction = app.session.begin_context_recalculation("compacting".into());
    let value = lua.create_table().unwrap();
    value.set("action", "abort").unwrap();

    assert!(callback.call::<()>(value).is_err());
    smelt_harness::session::lua::scope(&mut app.session, || ());

    assert_eq!(app.working_probe().phase_label(), Some("working"));
    assert!(matches!(
        response.try_recv().unwrap().decision,
        smelt_kernel::RequestDecision::Continue
    ));
}

#[test]
fn queued_compaction_handoff_preserves_overrides_and_honors_cancellation() {
    use crossterm::event::KeyCode;
    use protocol::{EngineEvent, UiCommand};

    for cancel in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_turn(42);
        let (callback, mut response) = pending_prepare_reply(&mut app, 42);
        let _compaction = app.session.begin_context_recalculation("compacting".into());
        assert!(app.run_lua(
            r#"
            smelt.engine.submit_command({
                name = "queued",
                body = "override body",
                overrides = { reasoning_effort = "high" },
                display = "queued",
            })
        "#
        ));
        app.press(KeyCode::Enter);
        app.press(KeyCode::Enter);
        assert_eq!(app.current_turn_id(), Some(42));
        assert_eq!(app.working_probe().phase_label(), Some("compacting"));
        assert!(!app
            .drain_engine_sends()
            .iter()
            .any(|cmd| matches!(cmd, UiCommand::Cancel | UiCommand::StartTurn(_))));
        if cancel {
            // The first takes the queued command back, the second stops the turn.
            for _ in 0..2 {
                app.tui.cancel_work();
                app.sync();
            }
        }
        smelt_harness::session::lua::scope(&mut app.session, || {
            callback.call::<()>(mlua::Value::Nil)
        })
        .unwrap();
        let decision = response.try_recv().unwrap().decision;
        if cancel {
            assert!(matches!(decision, smelt_kernel::RequestDecision::Stop));
        } else {
            assert!(matches!(decision, smelt_kernel::RequestDecision::Finish));
            app.press(KeyCode::Enter);
            assert_eq!(app.current_turn_id(), Some(42));
        }
        app.dispatch_engine_event(EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
            turn_id: 42,
            history: None,
            meta: None,
        }));
        app.wait_for_turn_dispatch();
        let commands = app.drain_engine_sends();
        if cancel {
            assert!(!app.agent_running());
            assert!(!commands
                .iter()
                .any(|cmd| matches!(cmd, UiCommand::StartTurn(_))));
            assert!(app.prompt_source().contains("/queued"));
        } else {
            assert!(commands
                .iter()
                .any(|cmd| matches!(cmd, UiCommand::StartTurn(payload)
                if payload.input.provider_content().text_content() == "override body"
                    && payload.reasoning_effort == protocol::ReasoningEffort::High)));
            assert_eq!(app.queued_request_count(), 0);
        }
    }
}

#[test]
fn compaction_request_hook_completes_all_exit_paths() {
    use crossterm::event::KeyCode;
    use protocol::{EngineEvent, UiCommand};

    for handoff in [false, true] {
        for finish in ["reply", "drop", "reload", "malformed", "abort", "cancel"] {
            let mut app = TestApp::builder().build();
            app.start_turn(42);
            app.session.lua.shared().hooks.prepare_request.clear();
            assert!(app.run_bundled_lua(
                r#"
                smelt.engine.on_prepare_request(function(_, reply)
                    _G.pending_reply = reply
                    _G.compaction = __smelt_internal.session._context_recalculation("compacting")
                __smelt_internal.session._set_compaction_preview("PENDING_SUMMARY")
                end)
            "#
            ));
            let (reply, mut response) = oneshot::channel();
            app.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            assert_eq!(app.working_probe().phase_label(), Some("compacting"));
            if handoff {
                app.type_text("NEXT_TASK");
                app.press(KeyCode::Enter);
                app.press(KeyCode::Enter);
                app.press(KeyCode::Enter);
                assert_eq!(app.current_turn_id(), Some(42));
            }
            app.drain_engine_sends();
            match finish {
                "reply" => assert!(app
                    .run_session_lua("pending_reply(nil); pending_reply(nil)")
                    .is_ok()),
                "drop" => {
                    assert!(app
                        .run_session_lua("pending_reply = nil; collectgarbage('collect')")
                        .is_ok())
                }
                "reload" => app.reload_lua(),
                "malformed" => {
                    assert!(app
                        .run_session_lua("assert(not pcall(pending_reply, {action = 'abort'}))")
                        .is_ok())
                }
                "abort" => assert!(app
                    .run_session_lua(
                        "pending_reply({action = 'abort', message = 'terminal failure'})"
                    )
                    .is_ok()),
                "cancel" => {
                    app.session.finish_turn(TurnEnd::Cancelled { by: None });
                }
                _ => unreachable!(),
            }
            app.drive_lua_tasks();
            let decision = response
                .try_recv()
                .unwrap_or_else(|error| panic!("{finish}, handoff={handoff}: {error}"))
                .decision;
            match finish {
                "abort" => assert!(
                    matches!(decision, smelt_kernel::RequestDecision::Abort(message) if message == "terminal failure")
                ),
                "cancel" => assert!(matches!(decision, smelt_kernel::RequestDecision::Stop)),
                _ if handoff => {
                    assert!(matches!(decision, smelt_kernel::RequestDecision::Finish))
                }
                _ => assert!(matches!(decision, smelt_kernel::RequestDecision::Continue)),
            }
            assert!(
                app.session
                    .conversation
                    .request_hooks
                    .pending_run()
                    .is_none(),
                "{finish}, handoff={handoff}"
            );
            assert!(!app.session.core.busy.context_recalculating());
            assert!(!app.working_probe().is_compacting());
            assert!(
                app.compaction_preview_id().is_none(),
                "{finish}, handoff={handoff}"
            );
            if finish != "reload" {
                app.run_session_lua(
                    "assert(not compaction:alive()); assert(not compaction:remove())",
                )
                .unwrap();
            }
            if finish == "abort" {
                app.dispatch_engine_event(EngineEvent::Turn(protocol::TurnEvent::TurnError {
                    message: "terminal failure".into(),
                    kind: None,
                    retry_at_ms: None,
                }));
                assert_eq!(app.queued_request_count(), usize::from(handoff));
                assert!(!app
                    .drain_engine_sends()
                    .iter()
                    .any(|command| matches!(command, UiCommand::StartTurn(_))));
            } else if handoff && finish != "cancel" {
                app.press(KeyCode::Enter);
                assert_eq!(app.current_turn_id(), Some(42));
                app.dispatch_engine_event(EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                    turn_id: 42,
                    history: None,
                    meta: None,
                }));
                app.wait_for_turn_dispatch();
                assert!(app
                    .drain_engine_sends()
                    .iter()
                    .any(|command| matches!(command, UiCommand::StartTurn(payload)
                    if payload.input.provider_content().text_content() == "NEXT_TASK")));
                assert_eq!(app.queued_request_count(), 0);
            }
        }
    }
}

#[test]
fn compaction_handle_drop_and_hook_error_release_owned_work() {
    for error in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_turn(42);
        app.session.lua.shared().hooks.prepare_request.clear();
        assert!(app.run_bundled_lua(&format!(
            r#"
            smelt.engine.on_prepare_request(function(_, reply)
                _G.pending_reply = reply
                _G.compaction = __smelt_internal.session._context_recalculation("compacting")
                __smelt_internal.session._set_compaction_preview("PENDING_SUMMARY")
                if {error} then error("hook failed") end
            end)
        "#
        )));
        let (reply, mut response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        if !error {
            app.run_session_lua("compaction = nil; collectgarbage('collect')")
                .unwrap();
            assert!(app
                .session
                .conversation
                .request_hooks
                .pending_run()
                .is_some());
        } else {
            app.run_session_lua("assert(not compaction:alive())")
                .unwrap();
        }
        assert_eq!(app.working_probe().phase_label(), Some("working"));
        assert!(!app.session.core.busy.context_recalculating());
        assert!(app.compaction_preview_id().is_none());
        app.run_session_lua("pending_reply(nil)").unwrap();
        assert!(matches!(
            response.try_recv().unwrap().decision,
            smelt_kernel::RequestDecision::Continue
        ));
        assert!(app
            .session
            .conversation
            .request_hooks
            .pending_run()
            .is_none());
    }
}

#[test]
fn prepare_request_messages_are_released_when_the_hook_replies() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    app.session.lua.shared().hooks.prepare_request.clear();
    assert!(app
        .run_session_lua(
            r#"
        smelt.engine.on_prepare_request(function(request, reply)
            _G.kept_request = request
            _G.pending_reply = reply
        end)
    "#
        )
        .is_ok());
    let (reply, mut response) = oneshot::channel();
    app.dispatch_host_call(HostCall::PrepareRequest {
        turn_id: 42,
        messages: PreparedRequestMessages::model_only(vec![Message::user(Content::text("hello"))]),
        estimated_tokens: 0,
        reply,
    });
    assert!(app.run_session_lua("pending_reply(nil)").is_ok());
    assert!(matches!(
        response.try_recv().unwrap().decision,
        smelt_kernel::RequestDecision::Continue
    ));

    let error = app
        .run_session_lua("local _ = kept_request.messages")
        .unwrap_err();
    assert!(
        error.contains("only readable until the hook replies"),
        "{error}"
    );
}
