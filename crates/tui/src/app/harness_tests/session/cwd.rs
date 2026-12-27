use super::*;
use smelt_harness::session::config::CwdOwner;
use smelt_lifecycle::{CwdCause, CwdChange, LuaTransition};

fn tool_cwd_change(
    target: std::path::PathBuf,
    invocation: smelt_core::lua::ToolInvocationContext,
) -> LuaTransition<CwdOwner> {
    LuaTransition::cwd(CwdChange {
        target,
        cause: CwdCause::Move,
        owner: CwdOwner::Tool {
            invocation,
            completion: None,
        },
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bash_rename_of_cwd_keeps_the_next_request_and_relative_tools_working() {
    use engine::HostCall;
    use smelt_kernel::{PreparedRequestMessages, RequestDecision};

    async fn wait_for_bash(app: &mut TestApp, call_id: &str) {
        let deadline = smelt_test_support::wait::deadline();
        while !app.actions().iter().any(|action| {
            matches!(action,
            Action::EngineSend(command) if matches!(command.as_ref(),
                protocol::UiCommand::ToolResult { call_id: completed, .. } if completed == call_id))
        }) {
            assert!(std::time::Instant::now() < deadline, "bash tool stalled");
            app.feed_one(SourceEvent::LuaWakeup);
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    let environment = test_environment_guard();
    let parent = tempfile::tempdir().unwrap();
    let parent_path = std::fs::canonicalize(parent.path()).unwrap();
    let original = parent_path.join("EV charger holder");
    let renamed = parent_path.join("ev-charger-holder");
    std::fs::create_dir(&original).unwrap();
    std::env::set_current_dir(&original).unwrap();
    let mut app = TestApp::builder()
        .with_cwd(&original)
        .build_with_test_environment_guard(&environment);
    app.start_turn(42);
    app.session.lua.shared().hooks.prepare_request.clear();

    let command = format!(
        "if [ -e '{}' ]; then printf 'Destination already exists; not renaming.\\n'; exit 1; fi; mv '{}' '{}'",
        renamed.display(), original.display(), renamed.display()
    );
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(91),
        request_id: 91,
        call_id: "rename-cwd".into(),
        tool_name: "bash".into(),
        args: std::collections::HashMap::from([
            ("command".into(), command.into()),
            ("access".into(), "write".into()),
        ]),
    }));
    wait_for_bash(&mut app, "rename-cwd").await;
    assert!(app.actions().iter().any(|action| matches!(action,
        Action::EngineSend(command) if matches!(command.as_ref(),
            protocol::UiCommand::ToolResult {
                call_id,
                outcome:
                    protocol::ToolOutcome {
                        is_error: false,
                        ..
                    },
                ..
            }
            if call_id == "rename-cwd"))));
    assert_eq!(std::env::current_dir().unwrap(), renamed);

    let (reply, mut response) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(HostCall::PrepareRequest {
        turn_id: 42,
        messages: PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    let decision = response.try_recv().unwrap().decision;
    assert!(
        matches!(decision, RequestDecision::Continue),
        "{decision:?}"
    );
    app.wait_for_workspace();
    assert_eq!(app.session.core.env.cwd(), renamed);
    assert_eq!(app.core_probe().env.cwd(), renamed);
    assert_eq!(app.workspace_probe().cwd_path(), renamed);
    assert_eq!(app.session_snapshot().cwd.as_deref(), renamed.to_str());
    assert_eq!(
        std::env::var_os("PWD").as_deref(),
        Some(renamed.as_os_str())
    );
    assert!(app
        .drain_engine_sends()
        .iter()
        .any(|command| matches!(command,
        protocol::UiCommand::UpdateAgentProjectContext(context) if context.cwd == renamed)));
    assert!(app
        .session
        .model_history_messages()
        .unwrap()
        .iter()
        .any(
            |message| message.content.as_ref().is_some_and(|content| content
                .text_content()
                .contains(&format!(
                    "Current working directory: {}.",
                    renamed.display()
                )))
        ));

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(92),
        request_id: 92,
        call_id: "relative-write".into(),
        tool_name: "bash".into(),
        args: std::collections::HashMap::from([
            ("command".into(), "printf ok > probe.txt".into()),
            ("access".into(), "write".into()),
        ]),
    }));
    wait_for_bash(&mut app, "relative-write").await;
    assert_eq!(
        std::fs::read_to_string(renamed.join("probe.txt")).unwrap(),
        "ok"
    );
}

#[test]
fn cwd_rename_refreshes_project_paths_at_workspace_boundaries() {
    use crossterm::event::KeyCode;
    use engine::HostCall;
    use smelt_kernel::{PreparedRequestMessages, RequestDecision};

    for boundary in ["reload", "request", "auto_reload", "switch"] {
        let environment = test_environment_guard();
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let original = root_path.join("original");
        let renamed = root_path.join("renamed");
        std::fs::create_dir_all(original.join(".smelt/runtime")).unwrap();
        std::fs::create_dir_all(original.join(".smelt/skills/local-probe")).unwrap();
        std::fs::write(
            original.join(".smelt/runtime/rename_probe.lua"),
            "return 42",
        )
        .unwrap();
        std::fs::write(
            original.join(".smelt/skills/local-probe/SKILL.md"),
            "---\nname: local-probe\ndescription: Local rename probe\n---\nUse local files.\n",
        )
        .unwrap();
        std::fs::write(original.join("AGENTS.md"), "Rename probe instructions").unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut app = TestApp::builder()
            .with_cwd(&original)
            .build_with_test_environment_guard(&environment);
        app.mark_project_trusted(&original).unwrap();
        app.reload_lua();
        let generation = app.session.lua.id();
        std::fs::rename(&original, &renamed).unwrap();
        app.mark_project_trusted(&renamed).unwrap();

        if boundary == "request" {
            app.start_turn(42);
            let (reply, mut response) = tokio::sync::oneshot::channel();
            app.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            assert!(matches!(
                response.try_recv().unwrap().decision,
                RequestDecision::Continue
            ));
            app.wait_for_workspace();
        } else {
            match boundary {
                "reload" => {
                    app.type_text("/reload");
                    app.press(KeyCode::Enter);
                }
                "auto_reload" => app.reload_lua_config(),
                "switch" => assert!(app.run_lua("smelt.session.switch_cwd('.')")),
                _ => unreachable!(),
            }
            app.wait_for_workspace();
        }
        assert_eq!(app.session.core.env.cwd(), renamed, "{boundary}");
        app.run_lua_result("assert(require('rename_probe') == 42)")
            .unwrap();
        app.run_session_lua("assert(require('rename_probe') == 42)")
            .unwrap();
        assert_eq!(
            app.session.lua.id(),
            generation.wrapping_add(1),
            "{boundary}"
        );
        assert_eq!(
            app.session.lua.manifest.target_cwd.as_deref(),
            Some(renamed.as_path())
        );
        assert!(app
            .session
            .lua
            .manifest
            .roots
            .iter()
            .all(|path| !path.starts_with(&original)));
        let skills = app.session.core.prompt_inputs.skills.info();
        let local = skills
            .iter()
            .find(|skill| skill.name == "local-probe")
            .unwrap();
        assert!(std::path::Path::new(&local.location).starts_with(&renamed));
    }
}

#[test]
fn failed_rename_transition_keeps_committed_state_and_can_be_retried() {
    use engine::HostCall;
    use smelt_kernel::{PreparedRequestMessages, RequestDecision};

    for boundary in ["request", "reload"] {
        let environment = test_environment_guard();
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let original = root_path.join("original");
        let renamed = root_path.join("renamed");
        let init = root_path.join("init.lua");
        std::fs::write(&init, "_G.rename_marker = 'original'").unwrap();
        std::fs::create_dir(&original).unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut app = TestApp::builder()
            .with_cwd(&original)
            .with_config_dir(&root_path)
            .build_with_test_environment_guard(&environment);
        let generation = app.lua_probe().id();
        let session_cwd = app.session_snapshot().cwd;
        std::fs::rename(&original, &renamed).unwrap();
        std::fs::write(&init, "error('rename config rejected')").unwrap();
        if boundary == "request" {
            app.start_turn(42);
            let (reply, mut response) = tokio::sync::oneshot::channel();
            app.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            assert!(
                matches!(response.try_recv().unwrap().decision, RequestDecision::Abort(error)
                if error.contains("rename config rejected"))
            );
            app.discard_turn(TurnEnd::Cancelled { by: None });
        } else {
            app.schedule_lua_reload(false);
            app.wait_for_workspace();
            assert!(app
                .session
                .lua
                .failure()
                .unwrap()
                .message
                .contains("rename config rejected"));
        }
        assert_eq!(std::env::current_dir().unwrap(), renamed);
        assert_eq!(app.core_probe().env.cwd(), original);
        assert_eq!(app.lua_probe().id(), generation);
        assert_eq!(app.lua_probe().shared().evaluation_cwd(), original);
        assert_eq!(app.session_snapshot().cwd, session_cwd);
        assert!(app.run_lua("assert(rename_marker == 'original')"));
        std::fs::write(&init, "_G.rename_marker = 'renamed'").unwrap();
        app.schedule_lua_reload(false);
        app.wait_for_workspace();
        assert_eq!(app.core_probe().env.cwd(), renamed);
        assert!(app.run_lua("assert(rename_marker == 'renamed')"));
    }
}

#[test]
fn a_session_load_releases_a_finished_tool_waiting_for_its_cwd() {
    let environment = test_environment_guard();
    let target = tempfile::TempDir::new().unwrap();
    let target = std::fs::canonicalize(target.path()).unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
    let original_cwd = app.core_probe().env.cwd();
    let invocation = smelt_core::lua::ToolInvocationContext {
        invocation_id: protocol::InvocationId::new(92),
        request_id: 92,
        execution_mode: protocol::ToolExecutionMode::Sequential,
    };
    app.start_turn(1);
    app.session
        .request_transition(tool_cwd_change(target, invocation));
    app.complete_lua_tool(invocation, "released-cwd".into(), "ok".into(), false, None);
    let _held = app.session.hold_transition();
    app.clear_actions();

    app.session.restore_session_cwd(None);

    app.wait_for_tool_result("released-cwd");
    let (content, is_error) = app
        .actions()
        .iter()
        .find_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                protocol::UiCommand::ToolResult {
                    call_id,
                    outcome:
                        protocol::ToolOutcome {
                            content, is_error, ..
                        },
                    ..
                } if call_id == "released-cwd" => Some((content.clone(), *is_error)),
                _ => None,
            },
            _ => None,
        })
        .expect("released tool result");
    assert!(is_error && content.contains("did not apply"), "{content}");
    assert!(!app.cwd_change_pending());
    assert_eq!(app.core_probe().env.cwd(), original_cwd);
    assert!(app.toast().is_none());
}

#[test]
fn prepared_tool_cwd_retains_input_and_discards_cancelled_results() {
    for cancel in [false, true] {
        let environment = test_environment_guard();
        let target = tempfile::TempDir::new().unwrap();
        let target = std::fs::canonicalize(target.path()).unwrap();
        let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
        let original_cwd = app.core_probe().env.cwd();
        let original_generation = app.lua_probe().id();
        let invocation = smelt_core::lua::ToolInvocationContext {
            invocation_id: protocol::InvocationId::new(91),
            request_id: 91,
            execution_mode: protocol::ToolExecutionMode::Sequential,
        };
        app.start_turn(1);
        app.session
            .request_transition(tool_cwd_change(target.clone(), invocation));
        app.complete_lua_tool(invocation, "prepared-cwd".into(), "ok".into(), false, None);
        let held = app.session.hold_transition();
        app.clear_actions();

        app.run_lua_task(
            "local out, err = smelt.session.switch_cwd((smelt.os.cwd())); assert(out == nil and err:find('owns the pending cwd transition'))"
        )
        .unwrap();
        app.type_text("input while preparing");
        assert_eq!(app.state().prompt_text, "input while preparing");
        assert_eq!(app.core_probe().env.cwd(), original_cwd);
        assert!(!app.actions().iter().any(|action| matches!(action,
            Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::ToolResult { .. }))));

        if cancel {
            app.discard_turn(TurnEnd::Cancelled { by: None });
            drop(held);
            app.feed_one(SourceEvent::LuaWakeup);
            assert_eq!(app.core_probe().env.cwd(), original_cwd);
            assert_eq!(app.lua_probe().id(), original_generation);
            assert!(!app.cwd_change_pending());
            assert!(!app.actions().iter().any(|action| matches!(action,
                Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::ToolResult { .. }))));
        } else {
            drop(held);
            app.feed_one(SourceEvent::LuaWakeup);
            app.wait_for_tool_result("prepared-cwd");
            app.wait_for_workspace();
            assert_eq!(app.core_probe().env.cwd(), target);
            assert_eq!(app.lua_probe().id(), original_generation.wrapping_add(1));
        }
        assert_eq!(app.state().prompt_text, "input while preparing");
    }
}

#[test]
fn restoring_current_session_cwd_discards_another_pending_transition() {
    let environment = test_environment_guard();
    let target = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
    let original_cwd = app.core_probe().env.cwd();
    app.session
        .request_transition(LuaTransition::cwd(CwdChange {
            target: target.path().to_owned(),
            cause: CwdCause::Move,
            owner: CwdOwner::Idle,
        }));
    app.session.restore_session_cwd(original_cwd.to_str());
    app.drain_idle_work();
    assert!(!app.cwd_change_pending());
    assert_eq!(app.core_probe().env.cwd(), original_cwd);
}
