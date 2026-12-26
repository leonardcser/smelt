use super::*;

fn goal_builder() -> TestAppBuilder {
    TestApp::builder().with_init_source("require('smelt.plugins.goal')")
}

fn assert_only_history_updates(app: &TestApp) {
    for action in app.actions() {
        if let Action::EngineSend(cmd) = action {
            assert!(
                matches!(
                    cmd.as_ref(),
                    // The title of the session follows its first prompt.
                    protocol::UiCommand::AppendHistoryItem { .. }
                        | protocol::UiCommand::EngineAsk(_)
                ),
                "goal control sent an unexpected engine command: {cmd:?}"
            );
        }
    }
}

#[test]
fn goal_auto_off_applies_while_agent_is_running() {
    let mut app = goal_builder().build();
    app.type_text("/goal finish the current work");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    let turn_id = app.current_turn_id().expect("goal starts a turn");
    app.clear_actions();

    app.type_text("/goal auto off");
    app.press(KeyCode::Enter);

    assert!(
        app.state().queued_inputs.is_empty(),
        "goal controls must not enter the message queue: {:?}",
        app.state().queued_inputs
    );
    assert!(app.run_lua(
        r#"
            local current = assert(require("smelt.goal").current())
            assert(current.state == "paused")
            assert(current.auto_continue == false)
        "#,
    ));
    assert_eq!(app.current_turn_id(), Some(turn_id));
    assert!(app.agent_running());
    assert_only_history_updates(&app);
    let frame = app.render_to_frame();
    assert!(frame.rows[0].contains(" PAUSED "), "{}", frame.text());
}

#[test]
fn goal_controls_apply_while_agent_is_running_without_changing_queued_messages() {
    let cases = [
        ("", "current.state == 'active'", "auto-continue: on"),
        ("status", "current.state == 'active'", "auto-continue: on"),
        ("progress validating", "current.progress.label == 'validating'", "goal progress updated"),
        ("summary Short goal", "current.summary == 'Short goal'", "goal summary updated"),
        ("pause", "current.state == 'paused' and not current.auto_continue", "goal paused"),
        ("resume", "current.state == 'active' and current.auto_continue", "goal resumed"),
        ("block waiting", "current.state == 'blocked' and current.reason == 'waiting' and not current.auto_continue", "goal marked blocked"),
        ("blocked waiting", "current.state == 'blocked' and current.reason == 'waiting' and not current.auto_continue", "goal marked blocked"),
        ("done", "current.state == 'done' and not current.auto_continue", "goal marked done"),
        ("clear", "current == nil", "goal cleared"),
        ("cancel", "current == nil", "goal cleared"),
        ("stop", "current == nil", "goal cleared"),
        ("auto on", "current.state == 'active' and current.auto_continue", "goal auto-continue on"),
        ("auto off", "current.state == 'paused' and not current.auto_continue", "goal auto-continue off"),
        ("auto false", "current.state == 'paused' and not current.auto_continue", "goal auto-continue off"),
        ("auto 0", "current.state == 'paused' and not current.auto_continue", "goal auto-continue off"),
    ];
    for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
        for (arg, check, notice) in cases {
            let mut app = goal_builder().build();
            app.type_text("/goal finish the current work");
            app.press(KeyCode::Enter);
            app.wait_for_turn_dispatch();
            app.feed_one(SourceEvent::Tick(0));
            if matches!(arg, "resume" | "auto on") {
                assert!(app
                    .run_session_lua(r#"require("smelt.goal").pause()"#)
                    .is_ok());
            }
            let turn_id = app.current_turn_id().expect("goal starts a turn");
            app.type_text("follow-up request");
            app.press(KeyCode::Enter);
            app.clear_actions();

            app.type_text(&format!("/goal {arg}"));
            app.press_mod(KeyCode::Enter, modifiers);

            assert_eq!(
                app.state().queued_inputs,
                vec!["follow-up request".to_string()],
                "/goal {arg} ({modifiers:?}) must leave existing queued messages alone"
            );
            assert!(
                app.run_session_lua(&format!(
                    r#"local current = require("smelt.goal").current(); assert({check})"#
                ))
                .is_ok(),
                "/goal {arg} ({modifiers:?})"
            );
            assert!(
                app.lua_messages_contain(notice),
                "/goal {arg} ({modifiers:?})"
            );
            assert_eq!(app.current_turn_id(), Some(turn_id));
            assert!(app.agent_running());
            assert_only_history_updates(&app);
        }
    }
}

#[test]
fn clear_goal_tool_removes_goal_and_context_without_interrupting_turn() {
    for state in ["active", "paused", "blocked", "done", "absent"] {
        let mut app = goal_builder().build();
        app.type_text("/goal finish the current work");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));
        let turn_id = app.current_turn_id().expect("goal starts a turn");
        match state {
            "paused" => assert!(app
                .run_session_lua(r#"require("smelt.goal").pause()"#)
                .is_ok()),
            "blocked" => assert!(app
                .run_session_lua(r#"require("smelt.goal").block("waiting")"#)
                .is_ok()),
            "done" => assert!(app
                .run_session_lua(r#"require("smelt.goal").complete()"#)
                .is_ok()),
            "absent" => assert!(app
                .run_session_lua(r#"require("smelt.goal").clear()"#)
                .is_ok()),
            _ => {}
        }
        app.type_text("follow-up request");
        app.press(KeyCode::Enter);
        app.clear_actions();

        app.session.dispatch_tool(
            1,
            protocol::InvocationId::new(1),
            "clear-goal".into(),
            "clear_goal".into(),
            Default::default(),
        );

        assert!(
            app.drain_engine_sends().iter().any(|cmd| matches!(
                cmd,
                protocol::UiCommand::ToolResult {
                    outcome:
                        protocol::ToolOutcome {
                            content,
                            is_error: false,
                            ..
                        },
                    ..
                }
                    if content == "goal cleared"
            )),
            "clear_goal from {state}"
        );
        assert_eq!(app.current_turn_id(), Some(turn_id));
        assert!(app.agent_running());
        assert_eq!(app.state().queued_inputs, vec!["follow-up request"]);
        assert!(app
            .run_session_lua(
                r#"
                local goal = require("smelt.goal")
                assert(goal.current() == nil)
                assert(goal.status_text() == nil)
                assert(goal.auto_continue_request() == nil)
            "#,
            )
            .is_ok());
        let frame = app.render_to_frame();
        assert!(!frame.rows[0].contains(" GOAL "), "{}", frame.text());
        assert!(!frame.rows[0].contains(" PAUSED "), "{}", frame.text());
        assert!(!frame.rows[0].contains(" BLOCKED "), "{}", frame.text());

        let raw =
            std::fs::read_to_string(app.session_storage_root().join("plugins").join("goal.json"))
                .unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let session_id = app.session_snapshot().id.clone();
        assert!(json["sessions"][session_id.as_str()].is_null());
        assert!(json["context_notes"][session_id.as_str()].is_null());
        app.reload_lua();
        assert!(app
            .run_session_lua(r#"assert(require("smelt.goal").current() == nil)"#)
            .is_ok());
    }
}

fn call_goal_tool(app: &mut TestApp, name: &str, args: serde_json::Value) -> (String, bool) {
    let args = args
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    app.session.dispatch_tool(
        1,
        protocol::InvocationId::new(1),
        "goal-tool".into(),
        name.into(),
        args,
    );
    app.drain_engine_sends()
        .into_iter()
        .find_map(|cmd| match cmd {
            protocol::UiCommand::ToolResult {
                outcome:
                    protocol::ToolOutcome {
                        content, is_error, ..
                    },
                ..
            } => Some((content, is_error)),
            _ => None,
        })
        .expect("goal tool returns a result")
}

#[test]
fn progress_preserves_auto_continue_until_verified_completion() {
    use serde_json::json;
    let mut app = goal_builder().build();
    app.run_session_lua(r#"assert(require("smelt.goal").create("verify replays"))"#)
        .unwrap();
    for (name, args) in [
        ("update_goal", json!({})),
        (
            "update_goal",
            json!({"progress":"Pass A", "state":"done", "reason":"placeholder"}),
        ),
        (
            "update_goal",
            json!({"progress":"Pass B", "state":"blocked", "reason":"placeholder"}),
        ),
        (
            "set_goal_state",
            json!({"state":"blocked", "reason":" Placeholder "}),
        ),
        (
            "set_goal_state",
            json!({"state":"done", "reason":"placeholder"}),
        ),
        ("set_goal_state", json!({"state":"done"})),
        (
            "set_goal_state",
            json!({"state":"paused", "reason":"waiting"}),
        ),
        (
            "set_goal_state",
            json!({"state":"blocked", "reason":"Missing replay", "progress":"Pass B"}),
        ),
    ] {
        assert!(call_goal_tool(&mut app, name, args).1, "{name}");
    }
    app.run_session_lua(
        r#"
        local goal = require("smelt.goal").current()
        assert(goal.state == "active" and goal.auto_continue and not goal.progress)
    "#,
    )
    .unwrap();
    assert!(!call_goal_tool(&mut app, "update_goal", json!({"progress":"Pass B"})).1);
    app.run_session_lua(r#"assert(require("smelt.goal").auto_continue_request())"#)
        .unwrap();
    assert!(
        !call_goal_tool(
            &mut app,
            "set_goal_state",
            json!({"state":"done", "reason":"All replays passed"})
        )
        .1
    );
    app.run_session_lua(
        r#"
        local goal = require("smelt.goal").current()
        assert(goal.state == "done" and not goal.auto_continue and goal.progress.label == "Pass B")
        assert(goal.reason == "All replays passed")
    "#,
    )
    .unwrap();
}

#[test]
fn agent_resume_restores_original_mode_only_for_agent_blocks() {
    use serde_json::json;
    let mut app = goal_builder().build();
    let block = json!({"state":"blocked", "reason":"Missing replay"});
    let resume = json!({"state":"active", "reason":"Replay restored"});
    for auto in [true, false] {
        app.run_session_lua(&format!(
            r#"assert(require("smelt.goal").create("verify", {{ auto_continue = {auto} }}))"#
        ))
        .unwrap();
        assert!(!call_goal_tool(&mut app, "set_goal_state", block.clone()).1);
        assert!(!call_goal_tool(&mut app, "update_goal", json!({"progress":"Pass B"})).1);
        app.reload_lua();
        app.run_session_lua(r#"assert(not require("smelt.goal").auto_continue_request())"#)
            .unwrap();
        assert!(!call_goal_tool(&mut app, "set_goal_state", resume.clone()).1);
        app.run_session_lua(&format!(
            r#"
            local goal = require("smelt.goal").current()
            assert(goal.state == "active" and goal.auto_continue == {auto} and not goal.reason)
        "#
        ))
        .unwrap();
    }
    for command in ["pause", "block user request"] {
        assert!(!call_goal_tool(&mut app, "set_goal_state", block.clone()).1);
        app.run_session_lua(&format!(r#"require("smelt.goal").command("{command}")"#))
            .unwrap();
        assert!(call_goal_tool(&mut app, "set_goal_state", block.clone()).1);
        assert!(call_goal_tool(&mut app, "set_goal_state", resume.clone()).1);
        app.run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(not goal.auto_continue_request())
            goal.command("resume")
            assert(goal.auto_continue_request())
        "#,
        )
        .unwrap();
    }
}

#[test]
fn clear_goal_prevents_pending_auto_continuation() {
    let mut app = goal_builder().build();
    app.type_text("/goal finish the current work");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    app.wait_for_turn_dispatch();

    app.session.dispatch_tool(
        1,
        protocol::InvocationId::new(1),
        "clear-goal".into(),
        "clear_goal".into(),
        Default::default(),
    );
    app.drain_engine_sends();
    app.feed_one(SourceEvent::Tick(2000));
    app.tick_timers();
    app.wait_for_turn_dispatch();
    assert!(!app.agent_running());
    assert!(!app
        .drain_engine_sends()
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(_))));
    assert!(app
        .run_session_lua(r#"assert(require("smelt.goal").create("new goal"))"#)
        .is_ok());
}

#[test]
fn goal_creation_while_running_waits_until_its_turn_comes() {
    for prefix in ["/goal", "/goal set"] {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
            let mut app = goal_builder().build();
            app.type_text("initial request");
            app.press(KeyCode::Enter);
            app.wait_for_turn_dispatch();
            app.feed_one(SourceEvent::Tick(0));
            let turn_id = app.current_turn_id().expect("initial turn");
            app.clear_actions();

            let command = format!("{prefix} finish queued work");
            app.type_text(&command);
            app.press_mod(KeyCode::Enter, modifiers);

            assert!(app.run_lua(r#"assert(require("smelt.goal").current() == nil)"#));
            assert_eq!(app.current_turn_id(), Some(turn_id));
            assert!(app.agent_running());
            assert_eq!(app.state().queued_inputs, vec![command.clone()]);

            if modifiers == KeyModifiers::CONTROL {
                assert_only_history_updates(&app);
                let (reply, _response) = tokio::sync::oneshot::channel();
                app.dispatch_host_call(engine::HostCall::PrepareRequest {
                    turn_id,
                    messages: smelt_kernel::PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
                let steers: Vec<_> = app
                    .drain_engine_sends()
                    .into_iter()
                    .filter_map(|cmd| match cmd {
                        protocol::UiCommand::Steer { id, input } => Some((id, input)),
                        _ => None,
                    })
                    .collect();
                let [(id, input)] = &steers[..] else {
                    panic!("the goal is sent once: {steers:?}");
                };
                let content = input.provider_content();
                assert!(content.text_content().contains("# Continue goal"));
                app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                    protocol::TurnEvent::Steered {
                        turn_id,
                        ids: vec![*id],
                        delta: protocol::HistoryDelta::new(
                            app.session_message_count(),
                            vec![protocol::HistoryItem::user_command(
                                content.clone(),
                                "/goal finish queued work",
                            )
                            .with_sent_at_ms(1_742_567_823_000)],
                        ),
                    },
                )));
                assert!(app.state().queued_inputs.is_empty());
                assert_eq!(app.current_turn_id(), Some(turn_id));
            } else {
                assert_only_history_updates(&app);
                app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
                app.wait_for_turn_dispatch();
                assert_ne!(app.current_turn_id(), Some(turn_id));
                assert!(app.drain_engine_sends().iter().any(|cmd| matches!(
                    cmd,
                    protocol::UiCommand::StartTurn(payload)
                        if payload.input.provider_content().text_content().contains("finish queued work")
                )));
                assert!(app.state().queued_inputs.is_empty());
            }
            assert!(app.agent_running());
            assert!(app.run_lua(
                r#"
                    local current = assert(require("smelt.goal").current())
                    assert(current.objective == "finish queued work")
                    assert(current.state == "active" and current.auto_continue)
                "#,
            ));
            let frame = app.render_to_frame();
            assert!(
                frame.rows[0].contains(" GOAL  finish queued work"),
                "{}",
                frame.text()
            );
        }
    }
}

#[test]
fn lua_goal_renders_top_banner_not_statusline() {
    let mut app = goal_builder().build();
    app.set_terminal_size(60, 16);

    assert!(app
        .run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(goal.create("finish the dedicated goal banner", { auto_continue = false }))
        "#,
        )
        .is_ok());

    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].contains(" GOAL  finish the dedicated goal banner"),
        "frame:\n{}",
        frame.text()
    );
    assert!(
        frame.rows[0].trim_end().ends_with("manual"),
        "manual active goals should show right-side mode:\n{}",
        frame.text()
    );
    assert!(
        !frame.rows[15].contains("finish the dedicated goal banner"),
        "statusline should not contain the goal:\n{}",
        frame.text()
    );
    assert!(
        frame.styles[0].iter().any(|style| style.bg.is_some()),
        "banner should paint a dedicated background"
    );
}

#[test]
fn lua_goal_banner_is_fully_selectable() {
    let mut app = goal_builder().build();
    app.set_terminal_size(48, 16);

    assert!(app
        .run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(goal.create("copy every cell in the top bar", { auto_continue = false }))
        "#,
        )
        .is_ok());
    app.render_silent();

    let win_id = app
        .ui_probe()
        .named_win("smelt.headerline")
        .expect("headerline window");
    let buf_id = app.ui_probe().win(win_id).expect("headerline win").buf;
    let buf = app.ui_probe().buf(buf_id).expect("headerline buffer");
    let spans = buf.highlights_at(0);

    assert!(!spans.is_empty(), "banner should be highlighted");
    assert!(
        spans.iter().all(|span| span.meta.selectable),
        "every banner highlight should stay selectable: {spans:?}"
    );
}

#[test]
fn lua_goal_state_writes_nested_session_updates_immediately() {
    let mut app = goal_builder().build();
    let session_id = app.session_snapshot().id.clone();

    assert!(app
        .run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(goal.create("persist goal state updates", { auto_continue = true }))
            assert(goal.update_status({ progress = "1/2" }))
            assert(goal.block("waiting for persisted blocker"))
        "#,
        )
        .is_ok());

    let state_path = app.session_storage_root().join("plugins").join("goal.json");
    let raw = std::fs::read_to_string(&state_path).unwrap_or_else(|err| {
        panic!("read {}: {err}", state_path.display());
    });
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let goal = &json["sessions"][session_id.as_str()];

    assert_eq!(goal["objective"], "persist goal state updates");
    assert_eq!(goal["state"], "blocked");
    assert_eq!(goal["reason"], "waiting for persisted blocker");
    assert_eq!(goal["progress"]["label"], "1/2");
    assert_eq!(goal["auto_continue"], false);
}

#[test]
fn lua_goal_state_restores_for_same_resumed_session_id() {
    let runtime = tempfile::TempDir::new().expect("create shared runtime root");
    let session_id = {
        let mut app = goal_builder().with_runtime_home(runtime.path()).build();
        let session_id = app.session_snapshot().id.clone();
        assert!(app
            .run_session_lua(
                r#"
                local goal = require("smelt.goal")
                assert(goal.create("restore persisted goal on resume", { auto_continue = false }))
                assert(goal.update_status({ progress = "saved" }))
            "#,
            )
            .is_ok());
        session_id
    };

    let mut resumed = goal_builder()
        .with_runtime_home(runtime.path())
        .with_session_id(session_id)
        .build();

    assert!(resumed
        .run_session_lua(
            r#"
            local current = assert(require("smelt.goal").current())
            assert(current.objective == "restore persisted goal on resume")
            assert(current.state == "active")
            assert(current.auto_continue == false)
            assert(current.progress.label == "saved")
        "#,
        )
        .is_ok());
}

#[test]
fn lua_goal_banner_keeps_progress_visible_with_long_objective() {
    let mut app = goal_builder().build();
    app.set_terminal_size(48, 16);

    assert!(app.run_session_lua(
        r#"
            local goal = require("smelt.goal")
            assert(goal.create("finish a very long objective that would otherwise hide the stage label", { auto_continue = true }))
            assert(goal.update_status({ progress = "Step 1/3, diagnosing" }))
        "#,
    ).is_ok());

    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].contains("Step 1/3, diagnosing"),
        "progress should stay visible even when the objective is truncated:\n{}",
        frame.text()
    );
    assert!(frame.rows[0].contains('…'), "frame:\n{}", frame.text());
    assert!(
        frame.rows[0].trim_end().ends_with("auto"),
        "frame:\n{}",
        frame.text()
    );
}

#[test]
fn lua_goal_banner_preserves_mode_when_fixed_chrome_overflows() {
    let mut app = goal_builder().build();
    app.set_terminal_size(10, 16);

    assert!(app
        .run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(goal.create("tiny", { auto_continue = false }))
        "#,
        )
        .is_ok());

    let frame = app.render_to_frame();
    assert_eq!(
        frame.rows[0].chars().count(),
        10,
        "frame:\n{}",
        frame.text()
    );
    assert!(
        frame.rows[0].trim_end().ends_with("manual"),
        "mode should be preserved even when label and mode fill the row:\n{}",
        frame.text()
    );
}

#[test]
fn lua_goal_banner_stays_above_transcript_scroll_pill() {
    let mut app = goal_builder().build();
    app.set_terminal_size(60, 16);

    assert!(app
        .run_session_lua(
            r#"
            local goal = require("smelt.goal")
            assert(goal.create("keep the banner visible", { auto_continue = false }))
        "#,
        )
        .is_ok());
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "earlier user message".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    for i in 0..40 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("assistant row {i:02}").into(),
        });
    }
    app.render_silent();
    assert!(app
        .run_lua_result(r#"smelt.transcript.win:reveal(31, { cursor = true })"#)
        .is_ok());

    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].contains(" GOAL  keep the banner visible"),
        "frame:\n{}",
        frame.text()
    );
    assert!(
        !frame.rows[0].contains("earlier user message"),
        "scroll pill should not cover the goal banner:\n{}",
        frame.text()
    );
}

#[test]
fn lua_goal_banner_uses_status_labels_and_unicode_ellipsis() {
    let mut app = goal_builder().build();
    app.set_terminal_size(36, 16);

    assert!(app.run_session_lua(
        r#"
            local goal = require("smelt.goal")
            assert(goal.create("finish a very long objective that must be truncated", { auto_continue = true }))
        "#,
    ).is_ok());
    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].starts_with(" GOAL "),
        "frame:\n{}",
        frame.text()
    );
    assert!(frame.rows[0].contains('…'), "frame:\n{}", frame.text());
    assert!(
        frame.rows[0].trim_end().ends_with("auto"),
        "frame:\n{}",
        frame.text()
    );

    assert!(app
        .run_session_lua(r#"assert(require("smelt.goal").pause())"#)
        .is_ok());
    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].starts_with(" PAUSED "),
        "frame:\n{}",
        frame.text()
    );
    assert!(
        !frame.rows[0].trim_end().ends_with("paused"),
        "paused label already communicates state:\n{}",
        frame.text()
    );

    assert!(app
        .run_session_lua(r#"assert(require("smelt.goal").block("waiting"))"#)
        .is_ok());
    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].contains("waiting"),
        "blocked banner should show the blocker reason:\n{}",
        frame.text()
    );
    assert!(
        frame.rows[0].starts_with(" BLOCKED "),
        "frame:\n{}",
        frame.text()
    );
    assert!(
        !frame.rows[0].trim_end().ends_with("blocked"),
        "blocked label already communicates state:\n{}",
        frame.text()
    );
}

#[test]
fn lua_command_continuation_carries_last_turn_elapsed_without_using_queue() {
    let mut app = TestApp::builder().build();
    let _ = app.drain_engine_sends();

    app.type_text("initial request");
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    let _ = app.drain_engine_sends();
    app.feed_one(SourceEvent::Tick(750));
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    app.wait_for_turn_dispatch();
    let token = app
        .conversation_probe()
        .turns
        .continuation
        .expect("completed turn continuation token");
    app.feed_one(SourceEvent::Tick(1200));

    assert!(app.run_session_lua(&format!(
        r#"
            assert(smelt.engine.submit_command({{ name = "goal", body = "continue body", display = "goal continue", continuation_token = {} }}) == false)
            assert(smelt.engine.submit_command({{ name = "goal", body = "continue body", display = "goal continue", continuation_token = {} }}))
        "#,
        token + 1,
        token
    )).is_ok());

    app.wait_for_turn_dispatch();
    assert!(app.queue_is_empty());
    assert_eq!(
        app.working_probe().elapsed(),
        Some(std::time::Duration::from_millis(750))
    );

    app.feed_one(SourceEvent::Tick(250));
    assert_eq!(
        app.working_probe().elapsed(),
        Some(std::time::Duration::from_millis(1000))
    );
}

#[test]
fn lua_goal_module_persists_and_updates_session_goal() {
    let mut app = TestApp::builder().build();

    assert!(app.run_session_lua(
        r#"
            require("smelt.plugins.goal")
            local goal = require("smelt.goal")
            local created = assert(goal.create("finish named context notes", { auto_continue = false }))
            assert(created.id ~= nil and created.id ~= "")
            assert(type(created.created_at_ms) == "number")
            assert(goal.current().objective == "finish named context notes")
            assert(goal.current().state == "active")
            assert(goal.update_status({ summary = "Context notes", progress = "Phase 1/2" }))
            assert(goal.current().summary == "Context notes")
            assert(goal.current().progress.label == "Phase 1/2")
            assert(goal.describe():find("auto%-continue: off"))
            assert(goal.describe():find("state: active", 1, true))
            assert(goal.describe():find("summary: Context notes", 1, true))
            assert(goal.describe():find("progress: Phase 1/2", 1, true))
            assert(goal.describe():find("id:"))
            assert(goal.pause())
            assert(goal.current().state == "paused")
            assert(goal.status_text():find("goal paused", 1, true))
            assert(goal.block("waiting for input"))
            assert(goal.current().state == "blocked")
            assert(goal.current().auto_continue == false)
            assert(goal.current().reason == "waiting for input")
            assert(goal.status_text():find("goal blocked", 1, true))
            assert(goal.complete())
            assert(type(goal.current().completed_at_ms) == "number")
            assert(goal.status_text() == nil)
            goal.clear()
            assert(goal.current() == nil)
        "#,
    ).is_ok());
}

#[test]
fn lua_goal_tools_separate_progress_from_lifecycle_changes() {
    let mut app = TestApp::builder().build();

    app.run_session_lua(r#"require("smelt.goal").setup()"#)
        .unwrap();
    let tools = app.session.lua.tool_defs(protocol::Audience::INTERACTIVE);
    let get = tools
        .iter()
        .find(|tool| tool.name == "get_goal")
        .expect("get_goal should be registered");
    assert_eq!(get.parameters["required"], serde_json::json!([]));

    let create = tools
        .iter()
        .find(|tool| tool.name == "create_goal")
        .expect("create_goal should be registered");
    assert!(create
        .description
        .contains("Do not infer goals from ordinary tasks"));

    let update = tools
        .iter()
        .find(|tool| tool.name == "update_goal")
        .unwrap();
    assert_eq!(
        update.parameters["required"],
        serde_json::json!(["progress"])
    );
    assert_eq!(
        update.parameters["properties"].as_object().unwrap().len(),
        1
    );
    let state = tools
        .iter()
        .find(|tool| tool.name == "set_goal_state")
        .unwrap();
    assert_eq!(
        state.parameters["required"],
        serde_json::json!(["state", "reason"])
    );
    assert_eq!(
        state.parameters["properties"]["state"]["enum"],
        serde_json::json!(["done", "blocked", "active"])
    );

    let clear = tools
        .iter()
        .find(|tool| tool.name == "clear_goal")
        .expect("clear_goal should be registered");
    assert!(clear
        .description
        .contains("only when the user explicitly asks"));
    assert!(clear.description.contains("clear, cancel, stop, or remove"));
    assert_eq!(clear.parameters["required"], serde_json::json!([]));
    assert_eq!(clear.parameters["properties"], serde_json::json!({}));
}

#[test]
fn lua_goal_auto_continue_scheduled_during_turn_starts_when_idle() {
    let mut app = TestApp::builder().build();
    let _ = app.drain_engine_sends();

    assert!(app.run_session_lua(
        r#"
            require("smelt.plugins.goal")
            local goal = require("smelt.goal")
            smelt.engine.state = function()
                return { turn_active = _G.__goal_running == true, continuation_token = 42, paused = false }
            end
            smelt.time.now_ms = function() return _G.__goal_now_ms or 0 end
            smelt.engine.submit_command = function(spec)
                _G.__goal_submit = spec
                return spec.continuation_token == 42
            end
            _G.__goal_running = true
            assert(goal.create("finish <the> & goal", { auto_continue = true }))
            goal.schedule_auto_continue(42)
            _G.__goal_now_ms = 1300
        "#,
    ).is_ok());

    app.feed_one(SourceEvent::Tick(1300));
    app.tick_timers();
    assert!(app
        .run_session_lua(
            r#"
        assert(_G.__goal_submit == nil)
        _G.__goal_running = false
        _G.__goal_now_ms = 1600
    "#
        )
        .is_ok());
    app.feed_one(SourceEvent::Tick(300));
    app.tick_timers();
    assert!(app.run_session_lua(
        r##"
            assert(_G.__goal_submit.name == "goal")
            assert(_G.__goal_submit.display == "goal continue")
            assert(_G.__goal_submit.continuation_token == 42)
            assert(_G.__goal_submit.body:find("# Continue goal", 1, true))
            assert(_G.__goal_submit.body:find("finish &lt;the&gt; &amp; goal", 1, true))
            assert(_G.__goal_submit.body:find("Call update_goal with progress when starting a meaningful phase", 1, true))
            assert(_G.__goal_submit.body:find("skip routine substeps and live activity", 1, true))
            assert(_G.__goal_submit.body:find("Preserve the original scope", 1, true))
            assert(_G.__goal_submit.body:find("Treat incomplete, indirect, weak, or missing evidence as not done", 1, true))
            assert(_G.__goal_submit.body:find("call set_goal_state with state=done", 1, true))
            assert(_G.__goal_submit.body:find("call set_goal_state with state=blocked", 1, true))
        "##,
    ).is_ok());
}
