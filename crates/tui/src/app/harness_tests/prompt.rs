use super::*;
use protocol::TurnEvent;

#[test]
fn slash_completion_tab_accepts_command_name() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"smelt.cmd.register("tab-accept-regression", function() end, { description = "tab regression" })"#
    ));

    app.type_text("/tab-accept-regression");
    app.press(KeyCode::Tab);

    assert_eq!(app.state().prompt_text, "/tab-accept-regression ");
}

#[test]
fn argument_hint_goes_away_when_the_completed_command_runs() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"smelt.cmd.register("hinted-regression", function() end, { args = { "<hint-operand>" } })"#
    ));

    app.type_text("/hinted-regression");
    app.press(KeyCode::Tab);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("<hint-operand>"), "{frame}");
    app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);

    app.type_text("/hinted-regression");
    app.press(KeyCode::Enter);
    let frame = app.render_to_frame().text();
    assert_eq!(app.state().prompt_text, "");
    assert!(!frame.contains("<hint-operand>"), "{frame}");
}

/// Finish a streamed text block by starting a tool call, which refreshes the autocomplete sources.
fn stream_text_then_tool_call(app: &mut TestApp) {
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "Listing files.".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            tool_name: "bash".into(),
            invocation_id: protocol::InvocationId::new(1),
            call_id: "call".into(),
            args: std::collections::HashMap::from([("command".into(), "ls".into())]),
            called_at_ms: 0,
        },
    )));
    app.tui.tick_runtime();
    app.drive_lua_tasks();
}

#[test]
fn dismissed_slash_completion_stays_closed_until_the_text_changes() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result("require('smelt.plugins.autocomplete')")
        .unwrap();
    app.drive_lua_tasks();
    app.start_turn(1);
    app.type_text("/mod");
    assert!(app.has_pickers());
    app.press(KeyCode::Esc);
    assert!(!app.has_pickers());

    stream_text_then_tool_call(&mut app);
    assert!(!app.has_pickers());
    assert_eq!(app.state().prompt_text, "/mod");

    app.type_text("e");
    assert!(app.has_pickers());
}

#[test]
fn agent_output_does_not_open_a_completer_under_a_moved_cursor() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        require('smelt.plugins.autocomplete')
        smelt.prompt.register_completer({
          detect = function(_, cpos) if cpos == 1 then return 0 end end,
          matches = function() return { { label = 'candidate' } } end,
          accept = function() end,
        })
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.start_turn(1);
    app.type_text("a");
    assert!(app.has_pickers());
    app.type_text("b");
    assert!(!app.has_pickers());
    app.press(KeyCode::Left);
    assert!(!app.has_pickers());

    stream_text_then_tool_call(&mut app);
    assert!(!app.has_pickers());
}

#[test]
fn slash_completion_prefers_a_name_to_a_description() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        smelt.cmd.register("alpha-example", function() end, {description = "quartz"})
        smelt.cmd.register("open-quartz", function() end, {description = "choose"})
    "#,
    )
    .unwrap();
    app.type_text("/quartz");
    let frame = app.render_to_frame();
    let desc = frame
        .rows
        .iter()
        .position(|s| s.contains("alpha-example"))
        .unwrap();
    let name = frame
        .rows
        .iter()
        .position(|s| s.contains("open-quartz"))
        .unwrap();
    assert!(desc < name, "{}", frame.text());
    for row in [desc, name] {
        let col = frame.rows[row].find("quartz").unwrap();
        assert_ne!(frame.styles[row][col].bold, frame.styles[row][col - 1].bold);
    }
    app.set_terminal_size(21, 18);
    let narrow = app.render_to_frame();
    assert!(
        narrow
            .rows
            .iter()
            .any(|s| s.contains("alpha") && s.contains("quartz")),
        "{}",
        narrow.text()
    );
    app.press(KeyCode::Tab);
    assert_eq!(app.state().prompt_text, "/open-quartz ");
}

#[test]
fn command_argument_words_keep_their_boundaries_in_local_lua() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.cmd.register('inspect-words', function(ctx)
            assert(ctx.source == 'lua' and ctx.name == 'inspect-words' and ctx.text == nil)
            assert(ctx.args[1] == 'two words' and ctx.args[2] == '')
            assert(ctx.flags.verbose and ctx.rest[1] == '--literal')
            inspected = true
        end, {spec={args='ARGS', rest='REST', flags={{name='verbose',kind='boolean'}}}})
        smelt.cmd.run('inspect-words', {'two words', '', '--verbose', '--', '--literal'})
    "#,
    )
    .unwrap();
    app.settle_lua();
    assert!(app.eval_lua::<bool>("return inspected").unwrap());
}

#[test]
fn slash_completion_keeps_text_after_cursor() {
    for tail in ["fix this", " fix this"] {
        for accept in [KeyCode::Tab, KeyCode::Enter] {
            let case = format!("{accept:?} with tail {tail:?}");
            let mut app = TestApp::builder().build();
            app.run_lua_result(
                r#"smelt.cmd.register("keep-tail", function(ctx) assert(ctx.source == 'terminal'); keep_tail_arg = ctx.text end)"#,
            )
            .unwrap();
            app.type_text(tail);
            app.press(KeyCode::Home);
            app.type_text("/keep-t");
            app.press(accept);

            if accept == KeyCode::Tab {
                assert_eq!(app.prompt_source(), "/keep-tail fix this", "{case}");
                app.type_text("x");
                assert_eq!(app.prompt_source(), "/keep-tail xfix this", "{case}");
            } else {
                app.settle_lua();
                let arg = app.eval_lua::<Option<String>>("return keep_tail_arg");
                assert_eq!(arg.unwrap().as_deref(), Some("fix this"), "{case}");
                assert_eq!(app.prompt_source(), "", "{case}");
            }
        }
    }
}

#[test]
fn slash_completion_stays_within_a_prompt_narrowed_by_a_sidebar() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    assert!(app.run_lua(
        r#"
        smelt.cmd.register("zzsidebar", function() end, {
            description = "a description far too long to fit beside the sidebar at all",
        })
        local side = smelt.buf.new({ readonly = true })
        local rows = {}
        for i = 1, 40 do rows[i] = "SIDE" end
        side:set_lines(rows)
        smelt.ui.source('screen.right', 'sidebar', function()
            return smelt.win.new(side, { surface = 'list_inert' })
        end, { height = 'fill' })
        "#
    ));
    app.render();

    app.type_text("/zzsidebar");
    let frame = app.render_to_frame().text();
    let row = frame
        .lines()
        .find(|line| line.contains("a description"))
        .unwrap_or_else(|| panic!("picker row missing:\n{frame}"));
    assert!(
        row.contains('…'),
        "the description should end in an ellipsis where the prompt ends:\n{frame}"
    );
    assert!(
        row.trim_end().ends_with("SIDE"),
        "the picker should leave the sidebar showing beside it:\n{frame}"
    );
}

#[test]
fn prompt_picker_and_notification_stay_under_a_floating_window() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    // A game over everything above the prompt chrome, the way snake floats.
    assert!(app.run_lua(
        r#"
        smelt.cmd.register("zzunder", function() end, { description = "UNDER" })
        local game = smelt.buf.new({ readonly = true })
        local rows = {}
        for i = 1, 18 do rows[i] = "GAME" end
        game:set_lines(rows)
        smelt.overlay.new({
            layout = smelt.ui.leaf(smelt.win.new(game, { surface = "readonly_text" })),
            anchor = "screen_at",
            row = 0,
            col = 0,
            width = 80,
            height = 20,
            modal = false,
        })
        "#
    ));
    app.render();

    app.type_text("/zzunder");
    app.tui.notify("NOTICE under the game".into());
    let frame = app.render_to_frame().text();
    assert!(
        app.state().picker_count > 0,
        "the picker should be open:\n{frame}"
    );
    assert!(
        !frame.contains("UNDER") && !frame.contains("NOTICE"),
        "the prompt's picker and notification should stay under the game:\n{frame}"
    );
    assert_eq!(
        frame.lines().filter(|line| line.contains("GAME")).count(),
        18,
        "the game should stay whole:\n{frame}"
    );
}

#[test]
fn notification_stays_within_a_prompt_narrowed_by_a_sidebar() {
    const SIDEBAR: &str = r#"
        local side = smelt.buf.new({ readonly = true })
        local rows = {}
        for i = 1, 40 do rows[i] = "SIDE" end
        side:set_lines(rows)
        smelt.ui.source('screen.right', 'sidebar', function()
            return smelt.win.new(side, { surface = 'list_inert' })
        end, { height = 'fill' })
    "#;
    const NOTICE: &str =
        "a notice far too long to fit beside the sidebar, so it ends where the prompt does";
    // Raised under the sidebar, and raised just before a reload brings the sidebar in.
    for notice_first in [false, true] {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(80, 24);
        app.render();
        if notice_first {
            app.tui.notify(NOTICE.into());
            app.render();
        }
        assert!(app.run_lua(SIDEBAR));
        app.render();
        if !notice_first {
            app.tui.notify(NOTICE.into());
        }

        let frame = app.render_to_frame().text();
        let row = frame
            .lines()
            .find(|line| line.contains("a notice"))
            .unwrap_or_else(|| panic!("notification row missing:\n{frame}"));
        assert!(
            row.contains('…'),
            "the notice should end in an ellipsis where the prompt ends:\n{frame}"
        );
        assert!(
            row.trim_end().ends_with("SIDE"),
            "the notice should leave the sidebar showing beside it:\n{frame}"
        );
    }
}

#[test]
fn prompt_chrome_stays_right_of_a_left_sidebar() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    assert!(app.run_lua(
        r#"
        smelt.cmd.register("zzleft", function() end, { description = "PICKER row" })
        local side = smelt.buf.new({ readonly = true })
        local rows = {}
        for i = 1, 40 do rows[i] = "SIDE" end
        side:set_lines(rows)
        smelt.settings.splits['screen.left'] = 17
        smelt.ui.source('screen.left', 'sidebar', function()
            return smelt.win.new(side, { surface = 'list_inert' })
        end, { height = 'fill' })
        "#
    ));
    app.render();
    app.start_turn(1);
    app.push_queued_message("QUEUED row".into());
    app.type_text("stashed");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.tui.notify("NOTICE row".into());
    let with_notice = app.render_to_frame().text();
    // The prompt's picker covers its notice.
    app.type_text("/zzleft");
    let with_picker = app.render_to_frame().text();

    for (frame, markers) in [
        (with_notice, ["NOTICE", "◌ stashed", "QUEUED"]),
        (with_picker, ["PICKER", "◌ stashed", "QUEUED"]),
    ] {
        for marker in markers {
            let row = frame
                .lines()
                .find(|line| line.contains(marker))
                .unwrap_or_else(|| panic!("{marker} row missing:\n{frame}"));
            assert!(
                row.starts_with("SIDE"),
                "the {marker} row should leave the sidebar showing beside it:\n{frame}"
            );
        }
    }
}

#[test]
fn slash_completion_accepts_current_command_from_a_terminal_burst() {
    for accept in [KeyCode::Enter, KeyCode::Tab] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.run_lua_result(
            r#"
            accepted_burst_command = false
            smelt.cmd.register("rewind-first", function()
                accepted_burst_command = true
            end)
            "#,
        )
        .unwrap();
        app.type_text("/r");
        assert!(app.state().picker_count > 0);

        let work = app.tui.lua.core_shared().begin_work();
        while app.tui.lua.core_shared().claim_work() {}
        for code in "ewind-first".chars().map(KeyCode::Char).chain([accept]) {
            app.tui
                .dispatch_terminal_event(crossterm::event::Event::Key(
                    crossterm::event::KeyEvent::new(code, KeyModifiers::NONE),
                ));
        }
        drop(work);
        app.settle_lua();

        if accept == KeyCode::Enter {
            assert!(app
                .eval_lua::<bool>("return accepted_burst_command")
                .unwrap());
            assert_eq!(app.prompt_source(), "");
        } else {
            assert_eq!(app.prompt_source(), "/rewind-first ");
        }
    }
}

#[test]
fn slash_completion_prefers_exact_mode_over_model() {
    let mut app = TestApp::builder().build();
    app.type_text("/mode");
    app.press(KeyCode::Tab);
    assert_eq!(app.state().prompt_text, "/mode ");
}

#[test]
fn partial_model_command_tab_then_enter_opens_model_picker() {
    let mut app = TestApp::builder().build();
    app.set_available_models(vec![smelt_core::config::ResolvedModel {
        key: "anthropic/claude-sonnet-4".into(),
        provider_name: "anthropic".into(),
        model_name: "claude-sonnet-4".into(),
        display_name: None,
        api_base: "https://api.anthropic.com".into(),
        api_key_env: "ANTHROPIC_API_KEY".into(),
        provider_type: "anthropic".into(),
        config: protocol::ModelConfig::default(),
        catalog: protocol::ModelCatalogMetadata::default(),
        agent: None,
    }]);

    app.type_text("/modl");
    app.press(KeyCode::Tab);
    assert_eq!(app.state().prompt_text, "/model ");

    app.press(KeyCode::Enter);

    let state = app.state();
    assert!(
        state.notification.is_none(),
        "opening the model picker should not report an error: {:?}",
        state.notification
    );
    assert!(state.picker_count > 0, "Enter should open the model picker");
    assert_eq!(state.prompt_text, "");
    let frame = app.render_to_frame().text();
    assert!(
        !frame.contains("[test/test-model]"),
        "the submitted command's argument placeholder remained visible:\n{frame}"
    );
}

#[test]
fn hidden_catalog_model_stays_out_of_picker_but_can_be_selected_explicitly() {
    let mut app = TestApp::builder().build();
    let model =
        |name: &str, display_name: &str, show_in_picker: bool| smelt_core::config::ResolvedModel {
            key: format!("codex/{name}"),
            provider_name: "codex".into(),
            model_name: name.into(),
            display_name: Some(display_name.into()),
            api_base: "https://chatgpt.com/backend-api/codex/responses".into(),
            api_key_env: String::new(),
            provider_type: "codex".into(),
            config: protocol::ModelConfig::default(),
            catalog: protocol::ModelCatalogMetadata {
                show_in_picker,
                ..Default::default()
            },
            agent: None,
        };
    app.set_available_models(vec![
        model("gpt-6-astra", "GPT-6-Astra", false),
        model("visible", "Visible Model", true),
    ]);

    app.type_text("/model");
    app.press(KeyCode::Enter);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("Visible Model"),
        "visible model missing:\n{frame}"
    );
    assert!(
        !frame.contains("GPT-6-Astra"),
        "hidden model leaked into picker:\n{frame}"
    );

    app.press(KeyCode::Esc);
    app.type_text("/model codex/gpt-6-astra");
    app.press(KeyCode::Enter);
    assert_eq!(
        app.core_probe()
            .config
            .active_model()
            .map(|model| model.key.as_str()),
        Some("codex/gpt-6-astra")
    );
}

#[test]
fn reasoning_slash_command_accepts_extended_levels() {
    let mut app = TestApp::builder().build();

    for (label, expected) in [
        ("xhigh", protocol::ReasoningEffort::XHigh),
        ("max", protocol::ReasoningEffort::Max),
        ("ultra", protocol::ReasoningEffort::Ultra),
    ] {
        app.type_text(&format!("/reasoning {label}"));
        app.press(KeyCode::Enter);
        assert_eq!(app.core_probe().config.reasoning_effort, expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_slash_command_updates_session_state_for_supported_model() {
    let mut app = TestApp::builder().build();
    app.configure_active_model_fast_mode("codex", true);

    app.type_text("/fast on");
    app.press(KeyCode::Enter);

    assert_eq!(app.session_snapshot().fast_mode, Some(true));
    assert!(!app.core_probe().config.settings.fast_mode);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd)
            if matches!(cmd.as_ref(), protocol::UiCommand::SetFastMode { enabled: true })
    )));
    app.press(KeyCode::F(12));
    let frame = app.render_to_frame().text();
    assert!(
        frame
            .lines()
            .any(|line| line.contains(" mode ") && line.contains("· fast ")),
        "the session tab lists fast mode:\n{frame}"
    );
    app.press(KeyCode::Esc);

    app.type_text("/fast off");
    app.press(KeyCode::Enter);
    assert_eq!(app.session_snapshot().fast_mode, Some(false));

    app.type_text("/fast toggle");
    app.press(KeyCode::Enter);
    assert_eq!(app.session_snapshot().fast_mode, Some(true));

    app.type_text("/fast");
    app.press(KeyCode::Enter);
    assert_eq!(app.session_snapshot().fast_mode, Some(false));
}

#[test]
fn fast_slash_command_enables_the_next_turn_payload() {
    for provider in ["codex", "claude-code"] {
        let mut app = TestApp::builder().build();
        app.configure_active_model_fast_mode(provider, true);

        app.type_text("/fast on");
        app.press(KeyCode::Enter);
        app.type_text("verify fast request");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));

        let fast_mode = app
            .actions()
            .iter()
            .find_map(|action| match action {
                Action::EngineSend(cmd) => match cmd.as_ref() {
                    protocol::UiCommand::StartTurn(payload) => Some(payload.fast_mode),
                    _ => None,
                },
                _ => None,
            })
            .expect("prompt submission should start a turn");
        assert!(fast_mode, "{provider}");
    }
}

#[test]
fn fast_slash_command_rejects_unsupported_model_or_provider() {
    for (provider, supported) in [("codex", false), ("openai", true)] {
        let mut app = TestApp::builder().build();
        app.configure_active_model_fast_mode(provider, supported);

        app.type_text("/fast on");
        app.press(KeyCode::Enter);

        assert_eq!(app.session_snapshot().fast_mode, Some(false), "{provider}");
        assert!(app.state().notification.is_some(), "{provider}");
        assert!(!app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd)
                if matches!(cmd.as_ref(), protocol::UiCommand::SetFastMode { .. })
        )));
    }
}

#[test]
fn fast_mode_is_restored_per_loaded_session() {
    let mut app = TestApp::builder().build();
    app.set_active_model_fast_mode_support(true);

    let mut enabled =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    enabled.fast_mode = Some(true);
    app.load_session(enabled);
    assert!(app.fast_mode());

    let mut disabled =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    disabled.fast_mode = Some(false);
    app.load_session(disabled);
    assert!(!app.fast_mode());
    assert!(!app.core_probe().config.settings.fast_mode);
}

#[test]
fn path_completion_tab_still_opens_for_path_tokens() {
    let mut app = TestApp::builder().build();
    let src = app.workspace_probe().cwd_path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(src.join("lib.rs"), "pub fn lib() {}\n").unwrap();

    app.type_text("src/");
    app.press(KeyCode::Tab);

    assert!(
        app.state().picker_count > 0,
        "Tab on a path token should open the path completion picker"
    );
}

#[test]
fn unknown_slash_prompt_submits_as_user_message() {
    let mut app = TestApp::builder().build();

    app.type_text("/not-a-command please answer normally");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.agent_running());
    assert!(
        app.state().notification.is_none(),
        "unknown slash text should not raise a command error"
    );
    assert_eq!(app.state().prompt_text, "");
    let sent = app.actions().iter().any(|action| match action {
        Action::EngineSend(cmd) => matches!(
            cmd.as_ref(),
            protocol::UiCommand::StartTurn(payload)
                if matches!(
                    &payload.input,
                    protocol::StartTurnInput::User { content, .. }
                        if content.text_content() == "/not-a-command please answer normally"
                )
        ),
        _ => false,
    });
    assert!(
        sent,
        "unknown slash text should reach the engine as a user message"
    );
}

#[test]
fn enter_renders_user_message_and_dispatches_turn() {
    let mut app = TestApp::builder().build();

    app.type_text("durable echo");
    app.press(KeyCode::Enter);

    assert_eq!(app.state().prompt_text, "");
    assert!(
        app.render_to_frame().text().contains("durable echo"),
        "submitted text should be visible in the transcript after Enter"
    );
    let dispatched = app.actions().iter().any(|action| {
        matches!(
            action,
            Action::EngineSend(cmd)
                if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(_))
        )
    });
    assert!(dispatched, "Enter dispatches a provider turn");
}

#[test]
fn question_keymap_after_prompt_attachment_is_not_plain_insertion() {
    let mut app = TestApp::builder()
        .with_vim(true)
        .with_mode(AgentMode::parse("yolo").expect("valid mode"))
        .build();
    assert!(app.run_lua(r#"smelt.keymap.set("", "?", function() end)"#));
    app.insert_attachment(String::new());
    app.render_silent();

    assert!(app.prompt_text_input_ready());
    assert!(app.prompt_plain_char_has_lua_keymap('?'));
    app.feed_one(SourceEvent::Term(Event::Key(KeyEvent {
        code: KeyCode::Char('?'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })));

    assert_eq!(
        app.state().prompt_text,
        crate::input::ATTACHMENT_MARKER.to_string()
    );
    assert_eq!(
        app.prompt_cpos(),
        crate::input::ATTACHMENT_MARKER.len_utf8()
    );
}

#[test]
fn queued_turn_preserves_work_elapsed() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::Tick(3_000));
    app.push_queued_message("follow up".to_string());

    let before = app.working_probe().elapsed().expect("live turn elapsed");
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        },
    )));
    app.wait_for_turn_dispatch();
    let after = app.working_probe().elapsed().expect("queued turn elapsed");

    let saved_elapsed_ms = app
        .conversation_probe()
        .session()
        .turn_metas
        .last()
        .map(|(_, meta)| meta.elapsed_ms)
        .expect("completed turn meta");

    assert!(
        app.agent_running(),
        "queued turn should start after its receipt"
    );
    assert_eq!(app.queued_request_count(), 0);
    assert_eq!(app.state().prompt_text, "");
    assert!(
        saved_elapsed_ms >= 3_000,
        "completed turn meta reset elapsed time: {saved_elapsed_ms}ms"
    );
    assert!(
        after >= before && after >= Duration::from_secs(3),
        "queued turn reset elapsed time: before {before:?}, after {after:?}"
    );
}

#[test]
fn engine_history_replacement_preserves_work_elapsed() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("old")));
    app.start_turn(1);
    app.feed_one(SourceEvent::Tick(750));

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryUpdated {
            turn_id: 1,
            update: protocol::HistoryDelta::new(
                0,
                vec![protocol::HistoryItem::user(protocol::Content::text("new"))],
            ),
        },
    )));

    assert_eq!(
        app.working_probe().elapsed(),
        Some(Duration::from_millis(750))
    );
}

#[test]
fn queued_timestamp_survives_waiting_and_promotion() {
    const SENT_AT_MS: u64 = 1_742_567_823_000;
    for disposition in ["complete", "promote", "interrupt"] {
        let mut app = TestApp::builder()
            .with_vim(false)
            .with_wall_time(std::time::UNIX_EPOCH + Duration::from_millis(SENT_AT_MS))
            .build();
        app.start_turn(1);
        app.type_text("Keep the original submission time.");
        assert_eq!(
            app.state().prompt_text,
            "Keep the original submission time."
        );
        app.press(KeyCode::Enter);
        assert!(app.next_queued_input_starts_turn());
        app.feed_one(SourceEvent::Tick(60_000));
        app.clear_actions();
        if disposition == "complete" {
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnComplete {
                    turn_id: 1,
                    history: None,
                    meta: None,
                },
            )));
        } else {
            app.press(KeyCode::Enter);
            if disposition == "interrupt" {
                app.feed_one(SourceEvent::Tick(60_000));
                app.clear_actions();
                app.press(KeyCode::Enter);
            }
        }
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));
        let input = app
            .actions()
            .iter()
            .find_map(|action| match action {
                Action::EngineSend(cmd) => match cmd.as_ref() {
                    protocol::UiCommand::StartTurn(payload) => Some(&payload.input),
                    protocol::UiCommand::Steer { input, .. } => Some(input),
                    _ => None,
                },
                _ => None,
            })
            .expect("queued input dispatched");
        assert_eq!(input.sent_at_ms(), Some(SENT_AT_MS), "{disposition}");
    }
}

#[test]
fn command_timestamp_survives_queueing_and_coroutine_yields() {
    const SENT_AT_MS: u64 = 1_742_567_823_000;
    for busy in ["idle", "queue_command", "queue_request"] {
        let mut app = TestApp::builder()
            .with_vim(false)
            .with_wall_time(std::time::UNIX_EPOCH + Duration::from_millis(SENT_AT_MS))
            .build();
        let behavior = if busy == "idle" { "run" } else { busy };
        assert!(app.run_lua(&format!(
            r#"
            smelt.cmd.register("delayed", function()
                smelt.task.external(function(id) _G.command_wait_id = id end)
                smelt.engine.submit_command({{ name = "delayed", body = "expanded body", display = "delayed" }})
            end, {{ busy = "{behavior}" }})
        "#
        )));
        if busy != "idle" {
            app.start_turn(1);
        }
        app.type_text("/delayed");
        app.press(KeyCode::Enter);
        app.feed_one(SourceEvent::Tick(60_000));
        if busy == "queue_command" {
            assert!(app.finish_turn());
        }
        assert!(app.lua_int_global("command_wait_id").is_some(), "{busy}");
        assert!(app.run_lua("smelt.task.resume(_G.command_wait_id, true)"));
        drive_lua_tasks(&mut app);
        if busy == "queue_request" {
            assert!(app.next_queued_input_starts_turn());
            app.feed_one(SourceEvent::Tick(60_000));
            assert!(app.finish_turn());
        }
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));
        let input = app
            .actions()
            .iter()
            .find_map(|action| match action {
                Action::EngineSend(cmd) => match cmd.as_ref() {
                    protocol::UiCommand::StartTurn(payload) => Some(&payload.input),
                    _ => None,
                },
                _ => None,
            })
            .expect("command dispatched");
        assert_eq!(input.provider_content().text_content(), "expanded body");
        assert_eq!(input.sent_at_ms(), Some(SENT_AT_MS), "{busy}");
        assert!(
            app.session_history().iter().any(|item| matches!(
                item,
                protocol::HistoryItem::User { content, sent_at_ms: Some(time), .. }
                    if content.text_content() == "expanded body" && *time == SENT_AT_MS
            )),
            "{busy}"
        );
    }
}

#[test]
fn request_queue_bindings_steer_running_turn() {
    for code in [KeyCode::Enter, KeyCode::Char('q')] {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.drain_engine_sends();

        app.type_text("steer this turn");
        app.clear_actions();
        app.press_mod(code, KeyModifiers::CONTROL);

        assert_eq!(app.queued_request_count(), 1);
        assert_eq!(app.state().prompt_text, "");
        let steered = app.actions().iter().any(|action| match action {
            Action::EngineSend(cmd) => matches!(
                cmd.as_ref(),
                protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "steer this turn"
            ),
            _ => false,
        });
        assert!(steered);
    }
}

fn start_stalled_web_search(app: &mut TestApp) {
    assert!(app
        .run_lua(r#"smelt.http.get = function() return smelt.task.external(function() end) end"#));
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(91),
        request_id: 91,
        call_id: "stalled-web-search".into(),
        tool_name: "web_search".into(),
        args: std::collections::HashMap::from([(
            "query".into(),
            serde_json::json!("intentional cancellation"),
        )]),
    }));
}

fn assert_no_cancellation_error(app: &mut TestApp) {
    let notification = app.toast();
    assert!(
        notification.is_none(),
        "intentional cancellation reported an error: {:?}",
        notification.map(|notification| notification.summary)
    );
}

#[test]
fn esc_esc_cancelling_web_search_does_not_report_an_error() {
    let mut app = TestApp::builder().build();
    start_stalled_web_search(&mut app);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);

    assert_no_cancellation_error(&mut app);
}

#[test]
fn queued_submit_cancelling_web_search_does_not_report_an_error() {
    let mut app = TestApp::builder().build();
    start_stalled_web_search(&mut app);
    app.type_text("start this next");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    assert_eq!(app.queued_request_count(), 1);

    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);

    assert_no_cancellation_error(&mut app);
}

#[test]
fn queued_request_stays_out_of_transcript_until_all_tools_finish() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    let tool_a = app.tool_started(
        "tool-a",
        "read_file",
        std::collections::HashMap::from([("file_path".to_string(), serde_json::json!("a.rs"))]),
    );
    let tool_b = app.tool_started(
        "tool-b",
        "read_file",
        std::collections::HashMap::from([("file_path".to_string(), serde_json::json!("b.rs"))]),
    );

    app.type_text("queued follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

    assert_eq!(app.queued_request_count(), 1);
    assert!(app.render_to_frame().text().contains("queued follow-up"));
    assert!(!app.transcript_buffer_text().contains("queued follow-up"));

    let finished = || protocol::ToolOutcome::new("done".into(), false, None);
    app.tool_finished(tool_a, "tool-a", finished(), Some(10));

    assert_eq!(app.pending_tool_invocation_ids(), [tool_b]);
    assert_eq!(app.queued_request_count(), 1);
    assert!(app.render_to_frame().text().contains("queued follow-up"));
    assert!(!app.transcript_buffer_text().contains("queued follow-up"));

    app.tool_finished(tool_b, "tool-b", finished(), Some(20));

    assert!(app.pending_tool_invocation_ids().is_empty());
    assert_eq!(app.queued_request_count(), 1);
    assert!(app.render_to_frame().text().contains("queued follow-up"));
    assert!(!app.transcript_buffer_text().contains("queued follow-up"));

    let transcript_blocks_before_ack = app.transcript_block_count();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::Steered {
            turn_id: 1,
            ids: vec![app.sent_steer_id("queued follow-up")],
            delta: protocol::HistoryDelta::new(
                0,
                vec![
                    protocol::HistoryItem::user(protocol::Content::text("queued follow-up"))
                        .with_sent_at_ms(1_742_567_823_000),
                ],
            ),
        },
    )));

    assert_eq!(app.queued_request_count(), 0);
    assert_eq!(app.state().prompt_text, "");
    assert_eq!(
        app.transcript_block_count(),
        transcript_blocks_before_ack + 1
    );
    assert!(app.render_to_frame().text().contains("queued follow-up"));
    let history = app.conversation_probe().transcript().history();
    assert!(history.window().iter().any(|id| matches!(
        history.block(*id),
        Some(smelt_core::Block::User { text, sent_at_ms: Some(1_742_567_823_000), .. })
            if text == "queued follow-up"
    )));
}

#[test]
fn steering_waits_for_transcript_work_before_acknowledging_input() {
    for cancel_before_apply in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("initial request");
        let before = app.session_message_count();
        app.type_text("keep this visible");
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "earlier output".into(),
            }));
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id: app.current_turn_id().expect("active turn"),
            ids: vec![app.sent_steer_id("keep this visible")],
            delta: protocol::HistoryDelta::new(
                before,
                vec![
                    protocol::HistoryItem::user(protocol::Content::text("keep this visible"))
                        .with_sent_at_ms(1_742_567_823_000),
                ],
            ),
        }));
        assert_eq!(app.state().queued_inputs, vec!["keep this visible"]);
        assert_eq!(app.session_message_count(), before);
        if cancel_before_apply {
            app.cancel();
            assert!(app.state().queued_inputs.is_empty());
            assert_eq!(app.state().prompt_text, "keep this visible");
            assert_eq!(app.session_message_count(), before);
            assert!(app.render_to_frame().text().contains("keep this visible"));
        } else {
            app.tui.apply_pending_transcript_work();
            assert!(app.state().queued_inputs.is_empty());
            assert_eq!(app.session_message_count(), before + 1);
            let frame = app.render_to_frame().text();
            assert!(frame.contains("keep this visible"), "{frame}");
            assert!(frame.contains("earlier output"), "{frame}");
        }
    }
}

#[test]
fn replayed_stale_or_invalid_steering_keeps_the_next_request_queued() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("initial request");
    let turn_id = app.current_turn_id().expect("active turn");
    let first_index = app.session_message_count();
    app.type_text("first follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let first_id = app.sent_steer_id("first follow-up");
    let delta = protocol::HistoryDelta::new(
        first_index,
        vec![
            protocol::HistoryItem::user(protocol::Content::text("first follow-up"))
                .with_sent_at_ms(1_742_567_823_000),
        ],
    );
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::Steered {
            turn_id,
            ids: vec![first_id],
            delta: delta.clone(),
        },
    )));
    app.type_text("next follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let block_count = app.transcript_block_count();
    for event in [
        protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id,
            ids: vec![first_id],
            delta: delta.clone(),
        }),
        protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id: turn_id + 1,
            ids: vec![first_id],
            delta: protocol::HistoryDelta::new(first_index + 1, delta.items.clone()),
        }),
        protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id,
            ids: vec![first_id],
            delta: protocol::HistoryDelta::new(first_index + 2, delta.items),
        }),
    ] {
        app.feed_one(SourceEvent::engine(event));
        assert_eq!(app.state().queued_inputs, vec!["next follow-up"]);
        assert_eq!(app.session_message_count(), first_index + 1);
        assert_eq!(app.transcript_block_count(), block_count);
        assert!(app.render_to_frame().text().contains("next follow-up"));
    }
}

fn user_item(text: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::user(protocol::Content::text(text)).with_sent_at_ms(1_742_567_823_000)
}

fn turn_complete(turn_id: u64) -> SourceEvent {
    SourceEvent::engine(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
        turn_id,
        history: None,
        meta: None,
    }))
}

#[test]
fn unqueueing_a_steer_the_engine_already_took_leaves_it_in_the_transcript_only() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("taken follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let id = app.sent_steer_id("taken follow-up");

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    assert_eq!(
        app.state().prompt_text,
        "",
        "the prompt waits for the engine's answer"
    );
    assert_eq!(app.state().queued_inputs, vec!["taken follow-up"]);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::Steered {
            turn_id: 1,
            ids: vec![id],
            delta: protocol::HistoryDelta::new(
                app.session_message_count(),
                vec![user_item("taken follow-up")],
            ),
        },
    )));

    assert_eq!(app.state().prompt_text, "");
    assert!(app.state().queued_inputs.is_empty());
    let frame = app.render_to_frame().text();
    assert_eq!(frame.matches("taken follow-up").count(), 1, "{frame}");
}

#[test]
fn a_turn_that_ends_during_an_unqueue_returns_its_input_to_the_prompt() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.start_turn(1);
    app.type_text("steered follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    app.type_text("next turn");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    assert_eq!(app.state().prompt_text, "");

    app.feed_one(turn_complete(1));

    assert_eq!(app.state().prompt_text, "steered follow-up\nnext turn");
    assert!(app.state().queued_inputs.is_empty());
    assert!(!app.agent_running(), "unqueued input starts no turn");
}

#[test]
fn a_steer_its_turn_did_not_take_starts_the_next_turn_once() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("untaken follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    app.clear_actions();

    app.feed_one(turn_complete(1));
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    let sent: Vec<_> = app
        .actions()
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(cmd) => match cmd.as_ref() {
                protocol::UiCommand::StartTurn(payload) => Some((
                    "turn",
                    payload.input.provider_content().text_content().into_owned(),
                )),
                protocol::UiCommand::Steer { input, .. } => Some((
                    "steer",
                    input.provider_content().text_content().into_owned(),
                )),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(sent, [("turn", "untaken follow-up".to_string())]);
}

#[test]
fn rewind_steered_message_restores_input_and_preserves_prior_transcript() {
    for rewind_state in ["live", "saved", "resumed"] {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("initial request");
        let turn_id = app.current_turn_id().expect("active turn");
        let assistant_idx = app.session_history().len();
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TextDelta {
                delta: "work before follow-up".into(),
            },
        )));
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::HistoryAppended {
                turn_id,
                delta: protocol::HistoryDelta::new(
                    assistant_idx,
                    vec![protocol::HistoryItem::Assistant(
                        protocol::AssistantStep::terminal(
                            Some(protocol::Content::text("work before follow-up")),
                            None,
                            Vec::new(),
                        ),
                    )],
                ),
            },
        )));
        let history_idx = app.session_history().len();
        app.type_text("changed my mind");
        app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
        let appended = protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id,
            ids: vec![app.sent_steer_id("changed my mind")],
            delta: protocol::HistoryDelta::new(
                history_idx,
                vec![
                    protocol::HistoryItem::user(protocol::Content::text("changed my mind"))
                        .with_sent_at_ms(1_742_567_823_000),
                ],
            ),
        });
        app.feed_one(SourceEvent::engine(appended.clone()));
        let block_count = app.transcript_block_count();
        app.feed_one(SourceEvent::engine(appended));
        assert_eq!(app.transcript_block_count(), block_count);
        let history = app.conversation_probe().transcript().history();
        assert_eq!(
            history.block_origin_at(history.window().len() - 1),
            Some(smelt_core::BlockOrigin::History(history_idx))
        );
        if rewind_state != "live" {
            app.save_session_and_flush();
            if rewind_state == "resumed" {
                app.cancel();
                app.save_session_and_flush();
                let session_id = app.session_snapshot().id;
                assert!(app.resume_session(&session_id));
            }
        }

        assert!(app.run_lua("smelt.cmd.run('rewind')"));
        app.wait_for_lua_dialog();
        app.press(KeyCode::Up);
        app.press(KeyCode::Enter);
        drive_lua_tasks(&mut app);
        app.wait_for_rewind();

        let frame = app.render_to_frame().text();
        assert_eq!(app.state().prompt_text, "changed my mind", "{frame}");
        assert_eq!(app.session_message_count(), history_idx, "{rewind_state}");
        assert!(frame.contains("work before follow-up"), "{frame}");
        assert!(!app.transcript_buffer_text().contains("changed my mind"));
        assert!(!frame.contains("cannot rewind session"), "{frame}");
        assert!(!app.agent_running());
    }
}

#[test]
fn engine_append_keeps_staged_user_row_and_links_each_new_user() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("initial request");
    let mut items = app.session_history().to_vec();
    let initial_history_len = items.len();
    let initial_block_count = app.transcript_block_count();
    let initial_block_id = app.conversation_probe().transcript().history().window()[0];
    let command = protocol::HistoryItem::User {
        content: protocol::Content::text("expanded command prompt"),
        display: Some("/review".into()),
        command: true,
        sent_at_ms: Some(1_742_567_823_000),
        image_placement: None,
    };
    let follow_up = protocol::HistoryItem::user(protocol::Content::text("second follow-up"));
    items.extend([command, follow_up]);
    let appended = protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
        turn_id: app.current_turn_id().expect("active turn"),
        delta: protocol::HistoryDelta::new(0, items),
    });
    app.feed_one(SourceEvent::engine(appended.clone()));
    app.feed_one(SourceEvent::engine(appended));

    assert_eq!(app.session_message_count(), initial_history_len + 2);
    let history = app.conversation_probe().transcript().history();
    assert_eq!(history.window().len(), initial_block_count + 2);
    assert_eq!(history.window()[0], initial_block_id);
    for offset in 0..2 {
        assert_eq!(
            history.block_origin_at(initial_block_count + offset),
            Some(smelt_core::BlockOrigin::History(
                initial_history_len + offset
            ))
        );
    }
    assert!(matches!(
        history.block(history.window()[initial_block_count]),
        Some(smelt_core::Block::User { text, command: true, sent_at_ms: Some(1_742_567_823_000), .. })
            if text == "/review"
    ));
    app.rewind_to_history_index(Some(initial_history_len + 1), false);
    app.wait_for_rewind();
    assert_eq!(app.state().prompt_text, "second follow-up");
    assert_eq!(app.session_message_count(), initial_history_len + 1);
    assert_eq!(app.transcript_block_count(), initial_block_count + 1);
}

#[test]
fn steering_during_streamed_tool_call_leaves_one_completed_transcript_row() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: "stream-1".into(),
            call_id: Some("read-1".into()),
            tool_name: Some("read_file".into()),
            native: false,
        },
    )));
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::ToolCallDraftFinished {
            stream_id: "stream-1".into(),
            call_id: "read-1".into(),
            tool_name: "read_file".into(),
            arguments: r#"{"file_path":"src/main.rs"}"#.into(),
        },
    )));

    app.type_text("queued follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let invocation_id = app.tool_started(
        "read-1",
        "read_file",
        std::collections::HashMap::from([(
            "file_path".to_string(),
            serde_json::json!("src/main.rs"),
        )]),
    );
    app.tool_finished(
        invocation_id,
        "read-1",
        protocol::ToolOutcome::new(
            "fn main() {}\n".into(),
            false,
            Some(serde_json::json!({
                "display_count": { "value": 1, "unit": "line" }
            })),
        ),
        Some(10),
    );
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::Steered {
            turn_id: 1,
            ids: Vec::new(),
            delta: protocol::HistoryDelta::new(
                0,
                vec![
                    protocol::HistoryItem::user(protocol::Content::text("queued follow-up"))
                        .with_sent_at_ms(1_742_567_823_000),
                ],
            ),
        },
    )));

    let transcript = app.render_to_frame().text();
    assert_eq!(
        transcript.matches("read_file").count(),
        1,
        "streaming draft was not reconciled with the completed tool:\n{transcript}"
    );
    assert!(!transcript.contains("0 lines"), "{transcript}");
    assert!(transcript.contains("1 line"), "{transcript}");
}

#[test]
fn stale_prompt_prediction_response_after_submit_is_ignored() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "How should I debug this failing test?",
    )));

    publish_turn_end(&mut app);
    let ask_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(
        ask_ids.len(),
        1,
        "prediction should issue one background ask"
    );
    let prediction_id = ask_ids[0];

    publish_input_submit(&mut app, "Run the focused test first");
    respond_ask_with_text(&mut app, prediction_id, "Run cargo test");

    let prompt = crate::app::PROMPT_WIN;
    assert_eq!(app.placeholder_text(prompt), None);
}

#[test]
fn prompt_top_names_the_model_the_provider_runs() {
    let mut app = TestApp::builder().build();
    let current = app.core_probe().config.available_models[0].clone();
    let claude_code = |name: &str, resolved: &str| {
        let mut model = current.clone();
        model.key = format!("claude-code/{name}");
        model.provider_name = "claude-code".into();
        model.model_name = name.into();
        model.provider_type = "claude-code".into();
        model.catalog.resolved = Some(resolved.into());
        model
    };
    let haiku = claude_code("haiku", "claude-haiku-5-5");
    let opus = claude_code("claude-opus-4-8", "claude-opus-4-8");
    let mut codex = current.clone();
    codex.key = "codex/gpt-6.1-sol".into();
    codex.provider_name = "codex".into();
    codex.model_name = "gpt-6.1-sol".into();
    codex.display_name = Some("GPT-6.1-Sol".into());
    codex.provider_type = "codex".into();
    app.set_available_models(vec![current, haiku, opus, codex]);

    let frame = app.render_to_frame().text();
    assert!(frame.contains("test/test-model"), "{frame}");
    app.apply_model("claude-code/haiku", false);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("claude-code/haiku-5-5"), "{frame}");
    app.apply_model("claude-code/claude-opus-4-8", false);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("claude-code/opus-4-8"), "{frame}");
    app.apply_model("codex/gpt-6.1-sol", false);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("codex/gpt-6.1-sol"), "{frame}");
}

#[test]
fn predictions_respect_the_setting() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "How should I debug this failing test?",
    )));
    let asks_after = |app: &mut TestApp, setup: &str| {
        assert!(app.run_lua(setup));
        publish_turn_end(app);
        engine_ask_ids(app.drain_engine_sends()).len()
    };

    assert_eq!(
        asks_after(&mut app, "smelt.settings.show_prediction = false"),
        0
    );
    assert_eq!(
        asks_after(&mut app, "smelt.settings.show_prediction = true"),
        1
    );
}

#[test]
fn predictions_quote_the_conversation_to_predict_the_user() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "add a verbose flag",
    )));
    app.session_append_history(protocol::HistoryItem::assistant(
        protocol::AssistantStep::terminal(
            Some(protocol::Content::text("Added. Should I document it?")),
            None,
            Vec::new(),
        ),
    ));
    publish_turn_end(&mut app);
    let messages = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|cmd| match cmd {
            protocol::UiCommand::EngineAsk(ask) => Some(ask.messages),
            _ => None,
        })
        .expect("prediction ask");
    // A request ending on the assistant would continue the assistant.
    let [message] = messages.as_slice() else {
        panic!("{messages:?}")
    };
    assert_eq!(message.role, protocol::Role::User);
    let text = message.content.as_ref().unwrap().text_content();
    assert!(
        text.contains("Developer: add a verbose flag\n\nAssistant: Added. Should I document it?"),
        "{text}"
    );
}

fn scrollable_transcript_app() -> TestApp {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 16);
    for i in 0..40 {
        app.push_transcript_block(smelt_core::Block::Text {
            content: format!("transcript row {i:02}").into(),
        });
    }
    app.render_to_frame();
    app
}

fn assert_transcript_is_pinned_to_bottom(app: &TestApp, action: &str) {
    let window = app.transcript_window();
    let viewport = window.viewport.expect("transcript viewport");
    let expected_top = viewport
        .total_rows
        .saturating_sub(crate::smelt_edit::RowIndex::from(viewport.rect.height));
    assert_eq!(
        window.scroll_top(),
        expected_top,
        "transcript was not at the numeric bottom after {action}"
    );
    assert!(
        window.is_following_tail(),
        "transcript stopped following the tail after {action}"
    );
}

fn pin_transcript_bottom_with_click(app: &mut TestApp) {
    let viewport = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let click = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: viewport.rect.x.saturating_add(4),
        row: viewport.rect.bottom().saturating_sub(2),
        modifiers: KeyModifiers::empty(),
    };
    app.feed_one(SourceEvent::Term(Event::Mouse(click)));
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            ..click
        },
    )));

    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.press(KeyCode::Char('p'));
    assert_eq!(app.state().app_focus, AppFocus::Prompt);

    let clicked = app.transcript_window();
    assert!(
        !clicked.is_following_tail(),
        "test setup must exercise a numerically bottom-pinned viewport"
    );
    assert!(
        clicked.document_view.selection_anchor.is_none()
            && !clicked.document_view.pointer_press_active(),
        "a click without a drag must not leave a selection active"
    );
    let viewport = clicked.viewport.expect("clicked transcript viewport");
    assert_eq!(
        clicked.scroll_top(),
        viewport
            .total_rows
            .saturating_sub(crate::smelt_edit::RowIndex::from(viewport.rect.height)),
        "click setup moved the transcript away from the bottom"
    );
}

#[test]
fn queue_unqueue_and_stash_keep_transcript_pinned_to_bottom() {
    let mut app = scrollable_transcript_app();
    assert_transcript_is_pinned_to_bottom(&app, "initial render");

    pin_transcript_bottom_with_click(&mut app);
    app.start_turn(1);
    app.type_text("queued follow-up");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    app.render_to_frame();
    assert_transcript_is_pinned_to_bottom(&app, "queue");

    pin_transcript_bottom_with_click(&mut app);
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.answer_withdraw();
    app.render_to_frame();
    assert_transcript_is_pinned_to_bottom(&app, "unqueue");

    pin_transcript_bottom_with_click(&mut app);
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.render_to_frame();
    assert_transcript_is_pinned_to_bottom(&app, "stash");

    pin_transcript_bottom_with_click(&mut app);
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.render_to_frame();
    assert_transcript_is_pinned_to_bottom(&app, "unstash");
}

#[test]
fn no_op_layout_invalidation_preserves_bottom_pinned_scroll_state() {
    let mut app = scrollable_transcript_app();
    pin_transcript_bottom_with_click(&mut app);
    let before = app.transcript_window();
    let before_viewport = before.viewport.expect("transcript viewport");

    assert!(app.run_lua("smelt.ui.invalidate()"));
    app.render_to_frame();

    let after = app.transcript_window();
    assert_eq!(
        after.viewport.expect("transcript viewport").rect,
        before_viewport.rect,
        "no-op layout invalidation changed transcript geometry"
    );
    assert_eq!(after.scroll_top(), before.scroll_top());
    assert!(
        !after.is_following_tail(),
        "no-op layout invalidation changed pinned scroll intent"
    );
}

#[test]
fn queue_layout_reflow_preserves_retained_transcript_selection() {
    let mut app = scrollable_transcript_app();
    let before = app.transcript_window();
    let before_viewport = before.viewport.expect("transcript viewport");
    assert!(
        before.document_view.active,
        "scrollable transcript must use document view"
    );

    let mut selection = before.document_view_state();
    let anchor = crate::smelt_edit::DocPosition {
        row: before.scroll_top().saturating_add(1),
        byte_col: 0,
    };
    // Retained row-selection endpoints must block tail restoration even while
    // document view is between projections.
    selection.active = false;
    selection.cursor = crate::smelt_edit::DocPosition {
        row: anchor.row.saturating_add(1),
        byte_col: 0,
    };
    selection.selection_anchor = Some(anchor);
    selection.selection_includes_cursor_cell = true;
    app.set_transcript_document_view(selection);
    app.pin_transcript_scroll(before.scroll_top());

    app.start_turn(1);
    app.type_text("queued while transcript selection is retained");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    app.render_to_frame();

    let after = app.transcript_window();
    assert!(
        after
            .viewport
            .expect("transcript viewport after queue")
            .rect
            .height
            < before_viewport.rect.height,
        "queue must shrink the transcript viewport to exercise layout reflow"
    );
    assert!(
        !after.is_following_tail(),
        "layout reflow must not replace retained selection intent with tail-follow"
    );
    assert_eq!(after.scroll_top(), before.scroll_top());
    assert_eq!(after.document_view.selection_anchor, Some(anchor));
}

#[test]
fn multiline_queued_preview_keeps_prompt_chrome_visible() {
    for height in [8, 12, 24] {
        for (modifiers, marker) in [(KeyModifiers::NONE, '›'), (KeyModifiers::CONTROL, '»')] {
            let mut app = TestApp::builder().with_vim(false).build();
            app.set_terminal_size(50, height);
            app.start_turn(1);
            app.render_to_frame();
            let draft = "first line\nsecond line\nthird line";
            app.feed_one(SourceEvent::Term(Event::Paste(draft.to_string())));
            assert!(app.agent_running(), "turn must be active before queueing");
            app.press_mod(KeyCode::Enter, modifiers);
            assert_eq!(app.state().queued_inputs, vec![draft]);
            assert_eq!(app.state().prompt_text, "");

            for _ in 0..2 {
                let frame = app.render_to_frame().text();
                assert!(
                    frame.contains("test-model"),
                    "top bar disappeared:\n{frame}"
                );
                assert!(
                    frame.contains(&format!("{marker} first line second line third line")),
                    "{frame}"
                );
                assert!(app.transcript_window().viewport.unwrap().rect.height >= 2);
            }

            app.press(KeyCode::Esc);
            app.press(KeyCode::Esc);
            if modifiers == KeyModifiers::CONTROL {
                app.answer_withdraw();
            }
            assert_eq!(app.state().prompt_text, draft);
            assert!(app.state().queued_inputs.is_empty());
            assert!(app.agent_running());
        }
    }
}

#[test]
fn queued_messages_collapse_to_keep_transcript_visible() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 10);
    app.start_turn(1);

    for i in 0..12 {
        app.push_queued_message(format!("follow-up {i}"));
    }
    app.render();

    let transcript_rect = app
        .ui_probe()
        .split_rect(crate::app::TRANSCRIPT_WIN)
        .expect("transcript has a rect");
    assert!(
        transcript_rect.height >= 2,
        "transcript should keep at least 2 rows, got {}",
        transcript_rect.height
    );

    let top_win = app
        .ui_probe()
        .named_win("smelt.prompt.top")
        .expect("top bar exists");
    let top_rect = app
        .ui_probe()
        .split_rect(top_win)
        .expect("top bar has a rect");
    assert!(
        top_rect.height <= 5,
        "top bar should be capped on a short terminal, got {}",
        top_rect.height
    );
}

#[test]
fn stale_prompt_prediction_response_after_custom_command_is_ignored() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "How should I debug this failing test?",
    )));

    publish_turn_end(&mut app);
    let ask_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(
        ask_ids.len(),
        1,
        "prediction should issue one background ask"
    );
    let prediction_id = ask_ids[0];

    let cmd = crate::app::custom_commands::CustomCommand {
        name: "fuzz-custom".to_string(),
        display: "fuzz-custom".to_string(),
        body: "Run the focused test first".to_string(),
        overrides: crate::app::custom_commands::CommandOverrides::default(),
    };
    assert!(
        app.start_custom_command_turn(cmd),
        "test app has a usable model"
    );

    respond_ask_with_text(&mut app, prediction_id, "Run cargo test");

    let prompt = crate::app::PROMPT_WIN;
    assert_eq!(app.placeholder_text(prompt), None);
}

#[test]
fn lua_prompt_text_strips_attachment_markers() {
    // Inserting an attachment seeds the prompt with U+FFFC + a backing id.
    // `smelt.prompt.text()` is the Lua-side accessor that history search,
    // pickers, and similar plugins use to snapshot the input - those
    // callers can't carry attachment ids, so leaking the marker byte
    // lets a marker round-trip back through `set_text` orphan an id.
    let mut app = TestApp::builder().build();
    app.insert_attachment("screenshot.png".into());
    assert!(app
        .prompt_source()
        .contains(smelt_buffer::ATTACHMENT_MARKER));
    let s: String = app
        .eval_lua("return smelt.prompt.text()")
        .expect("smelt.prompt.text");
    assert!(
        !s.contains(smelt_buffer::ATTACHMENT_MARKER),
        "prompt.text leaked marker byte: {s:?}"
    );
}

#[test]
fn fresh_vim_prompt_starts_in_insert_mode() {
    // Chat input ergonomics: even with vim enabled, the prompt starts
    // in Insert so the first keystroke types instead of navigating.
    let app = TestApp::builder().with_vim(true).build();
    assert_eq!(app.state().vim_mode, VimMode::Insert);
}

#[test]
fn prompt_docked_picker_does_not_get_tail_clobbered_on_first_render() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            smelt.cmd.register_picker("pick", {
              items = (function()
                local out = {}
                for i = 1, 12 do out[i] = { label = "item" .. i } end
                return out
              end)(),
              apply = function() end,
            })
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.type_text("/pick");
    app.render();

    app.press(KeyCode::Enter);
    app.feed_one(SourceEvent::LuaWakeup);
    app.render();

    // Locate the prompt-docked picker overlay (the slash completer's
    // own picker is closed on Enter).
    let leaf = (1u32..50)
        .map(crate::smelt_edit::OverlayId)
        .filter_map(|id| app.ui_probe().overlay(id))
        .filter_map(|ov| ov.layout.leaves_in_order().into_iter().next())
        .map(|p| WinId(p.0))
        .find(|&win| app.has_picker(win))
        .expect("a prompt-docked picker overlay should be open after /pick");

    let win = app.ui_probe().win(leaf).expect("picker leaf alive");
    let buf = app.ui_probe().buf(win.buf).expect("picker buf alive");
    let viewport_rows = win
        .viewport
        .map(|v| v.rect.height)
        .expect("picker leaf must have a viewport after render_normal");
    let total_rows = buf.line_count() as crate::smelt_edit::RowIndex;
    let max_scroll = total_rows.saturating_sub(viewport_rows as crate::smelt_edit::RowIndex);
    assert!(
        win.scroll_top() <= max_scroll,
        "picker scroll_top must stay within bounds on first render \
             (scroll_top={}, max_scroll={}, total_rows={}, viewport_rows={})",
        win.scroll_top(),
        max_scroll,
        total_rows,
        viewport_rows,
    );
}

#[test]
fn generic_prompt_buf_setters_keep_the_prompt_editable() {
    for setter in [r#"set_source("hel")"#, r#"set_lines({ "hel" })"#] {
        let mut app = TestApp::builder().with_vim(false).build();
        assert!(app.run_lua(&format!("smelt.prompt.win:buf():{setter}")));
        app.type_text("lo");
        assert_eq!(app.state().prompt_text, "hello", "{setter}");
    }
}

#[test]
fn idle_submit_restores_stash_without_a_blank_row() {
    for after_turn in [false, true] {
        let mut app = TestApp::builder().with_vim(false).build();
        if after_turn {
            app.start_turn(1);
        }
        let draft = "first line";
        app.type_text(draft);
        app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(app.state().prompt_text, "");
        let stashed = app.render_to_frame().text();
        assert!(stashed.contains("◌ stashed"), "{stashed}");
        if after_turn {
            assert!(app.finish_turn());
            assert!(!app.agent_running());
        }

        app.type_text("send this");
        app.press(KeyCode::Enter);

        assert_eq!(app.state().prompt_text, draft);
        let frame = app.render_to_frame().text();
        let top = app.ui_probe().named_win("smelt.prompt.top").unwrap();
        assert_eq!(app.ui_probe().split_rect(top).unwrap().height, 1, "{frame}");
        let bar_row = frame
            .lines()
            .position(|line| line.contains("test/test-model"))
            .unwrap();
        assert_eq!(
            frame.lines().nth(bar_row + 1),
            Some(" first line"),
            "{frame}"
        );
    }
}

#[test]
fn sent_message_restores_the_stash_and_clears_its_marker() {
    for (name, running, submit) in [
        ("idle", false, "send this"),
        ("queued during turn", true, "send this"),
    ] {
        let mut app = TestApp::builder().with_vim(false).build();
        if running {
            app.start_turn(1);
        }
        app.type_text("draft");
        app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
        let stashed = app.render_to_frame().text();
        assert!(stashed.contains("◌ stashed"), "{name}:\n{stashed}");

        app.type_text(submit);
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));

        assert_eq!(app.state().prompt_text, "draft", "{name}");
        let frame = app.render_to_frame().text();
        assert!(!frame.contains("◌ stashed"), "{name}:\n{frame}");
    }
}

#[test]
fn manual_stash_survives_sends_and_follows_the_rebound_key() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        require("smelt.plugins.auto_unstash"):remove()
        smelt.keymap.unset("", "<C-s>", { scope = "prompt" })
        smelt.keymap.set("i", "<C-b>", "stash", { scope = "prompt" })
        local prompt = smelt.prompt
        assert(not prompt.stash() and not prompt.unstash())
        prompt.set_text("draft")
        assert(prompt.stash() and prompt.is_empty())
        prompt.set_text("question")
        assert(not prompt.stash() and prompt.text() == "question")
        _G.kinds = {}
        smelt.events.on("prompt_submit", function(ev)
          if ev.empty and not ev.modal then table.insert(kinds, ev.kind) end
        end)
    "#,
    )
    .unwrap();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert_eq!(app.state().prompt_text, "");
    app.run_lua_result(r#"smelt.prompt.submit("next")"#)
        .unwrap();
    app.run_lua_result(r#"smelt.prompt.steer("now")"#).unwrap();
    assert_eq!(app.state().prompt_text, "");
    assert_eq!(
        app.eval_lua::<String>("return table.concat(kinds, ',')")
            .unwrap(),
        "send,turn,request"
    );
    let frame = app.render_to_frame().text();
    assert!(frame.contains("◌ stashed  ctrl+b restores"), "{frame}");
    app.press_mod(KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(app.state().prompt_text, "draft");
}

#[test]
fn auto_unstash_respects_a_plugin_borrowing_the_prompt() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.start_turn(1);
    app.run_lua_result(
        r#"
        local p = smelt.prompt
        p.set_text("draft")
        assert(p.stash())
        _G.lock = p.acquire()
        assert(not p.is_available())
        p.submit("first")
    "#,
    )
    .unwrap();
    assert_eq!(app.state().prompt_text, "");
    app.run_lua_result(
        r#"
        lock:remove()
        assert(smelt.prompt.is_available())
        smelt.prompt.submit("second")
    "#,
    )
    .unwrap();
    assert_eq!(app.state().prompt_text, "draft");
}

#[test]
fn quit_submitted_from_lua_during_a_turn_quits() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    assert!(app.run_lua(r#"smelt.prompt.submit(":quit")"#));

    assert!(app.tui.quit_is_pending());
    assert!(!app.agent_running());
}

#[test]
fn stash_can_be_restored_on_an_empty_submit_instead_of_continuing() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.insert_image_attachment("shot.png".into(), "data:image/png;base64,SHOT".into());
    app.run_lua_result(
        r#"
        local p = smelt.prompt
        assert(not p.is_empty() and p.stash())
        smelt.keymap.on_action("prompt", "submit", function()
            if p.is_empty() and p.unstash() then return end
            return false
        end)
    "#,
    )
    .unwrap();
    app.press(KeyCode::Enter);
    assert!(!app.agent_running());
    assert_eq!(app.prompt_attachment_count(), 1);
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    assert_eq!(app.prompt_attachment_count(), 0);
}

#[test]
fn commands_keep_the_stash() {
    for (name, running, submit) in [
        ("idle", false, "/fast on"),
        ("during turn", true, "/fast on"),
        ("completer", false, "/fast"),
        ("completer during turn", true, "/fast"),
    ] {
        let mut app = TestApp::builder().with_vim(false).build();
        if running {
            app.start_turn(1);
        }
        app.type_text("draft");
        app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);

        app.type_text(submit);
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));

        assert_ne!(app.state().prompt_text, "draft", "{name}");
        let frame = app.render_to_frame().text();
        assert!(frame.contains("◌ stashed"), "{name}:\n{frame}");
    }
}

#[test]
fn multiline_stash_keeps_prompt_top_bar_visible() {
    for height in [8, 10, 12, 24] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.set_terminal_size(50, height);
        app.render_to_frame();
        let draft = "first line\nsecond line\nthird line";
        app.type_text(draft);
        let before = app.render_to_frame().text();
        assert!(before.contains("test-model"), "{before}");

        let pasted = "another line\n".repeat(15);
        let mut expected = draft.to_string();
        for _ in 0..2 {
            app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
            assert_eq!(app.state().prompt_text, "");
            for text in ["", pasted.as_str()] {
                app.feed_one(SourceEvent::Term(Event::Paste(text.to_string())));
                let frame = app.render_to_frame().text();
                assert!(frame.contains("◌ stashed"), "height {height}:\n{frame}");
                assert!(
                    frame.contains("test-model"),
                    "top bar disappeared at height {height}:\n{frame}"
                );
                assert!(app.transcript_window().viewport.unwrap().rect.height >= 2);
            }
            app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
            expected = format!("{expected}\n{pasted}");
            assert_eq!(app.state().prompt_text, expected);
            let frame = app.render_to_frame().text();
            assert!(!frame.contains("◌ stashed"), "{frame}");
            assert!(frame.contains("test-model"), "{frame}");
        }
    }
}

#[test]
fn prompt_top_bar_chrome_click_focuses_prompt_without_selecting() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().build();
    app.push_transcript_block(smelt_core::Block::Text {
        content: "transcript".into(),
    });
    app.render_silent();
    app.focus_transcript();

    let top_bar = app
        .ui_probe()
        .named_win("smelt.prompt.top")
        .expect("prompt top bar window");
    let vp = app
        .ui_probe()
        .win(top_bar)
        .and_then(|w| w.viewport)
        .expect("prompt top bar viewport");
    let bar_row = vp.rect.y.saturating_add(vp.rect.height.saturating_sub(1));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: bar_row,
        column: vp.rect.x,
        modifiers: KeyModifiers::empty(),
    })));

    assert_eq!(app.state().app_focus, AppFocus::Prompt);
    assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));
    assert!(!app.ui_probe().any_drag_active());
    assert!(app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .is_empty());
}

#[test]
fn prompt_triple_click_event_pipeline_yanks_clicked_source_line() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(r#"smelt.prompt.set_text("first line\nsecond line\nthird line")"#));
    let (top, column) = prompt_content_cell(&mut app);
    let row = top + 1;
    let column = column + 2;

    for _ in 0..3 {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row,
            column,
            modifiers: KeyModifiers::empty(),
        })));
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            row,
            column,
            modifiers: KeyModifiers::empty(),
        })));
    }

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "second line"
    );
}

#[test]
fn keyboard_input_cancels_stale_prompt_mouse_endpoint() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    let (row, column) = prompt_content_cell(&mut app);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row,
        column,
        modifiers: KeyModifiers::empty(),
    })));
    assert!(
        app.ui_probe().any_drag_active(),
        "mouse down staged a drag endpoint"
    );

    app.type_text("Hello");

    assert_eq!(app.state().prompt_text, "Hello");
    assert_eq!(app.prompt_endpoint(), 5);
    assert_eq!(app.ui_probe().capture(), None);
    assert!(!app.ui_probe().any_drag_active());
}

#[test]
fn typing_after_turn_complete_keeps_prompt_cursor_coherent() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        },
    )));
    app.render_silent();

    for (idx, ch) in "Hello".chars().enumerate() {
        app.type_char(ch);
        assert_eq!(app.prompt_cpos(), idx + 1);
    }

    app.press(KeyCode::Left);
    app.type_char('!');

    assert_eq!(app.state().prompt_text, "Hell!o");
    assert_eq!(app.prompt_cpos(), 5);
}

#[test]
fn prompt_offsets_count_only_the_text_plugins_see() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("see ");
    app.insert_image_attachment("shot.png".into(), "data:image/png;base64,SHOT".into());
    app.type_text(" ok");
    assert!(app.run_lua(
        r#"
            local function check(label, got, want)
                if got ~= want then
                    error(("%s: got %q, want %q"):format(label, tostring(got), tostring(want)))
                end
            end
            check("text", smelt.prompt.text(), "see  ok")
            check("cursor", smelt.prompt.cursor(), 7)
            check("replace", smelt.prompt.replace_range(5, 7, "fine"), 9)
            check("replaced text", smelt.prompt.text(), "see  fine")
            check("set_cursor", smelt.prompt.set_cursor(4), 4)
            check("cursor after set", smelt.prompt.cursor(), 4)
        "#,
    ));
    assert_eq!(app.prompt_attachment_count(), 1);
    app.type_char('!');
    assert_eq!(
        app.state().prompt_text,
        format!("see {}! fine", smelt_buffer::ATTACHMENT_MARKER)
    );
}

#[test]
fn text_changed_callbacks_do_not_repark_prompt_cursor() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
            smelt.prompt.win:on("text_changed", function()
                smelt.prompt.set_cursor(0)
            end)
            "#,
    ));

    app.type_text("Hello");

    assert_eq!(app.state().prompt_text, "Hello");
    assert_eq!(app.prompt_cpos(), 5);
}

#[test]
fn text_changed_callbacks_keep_explicit_source_edits() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
            local edited = false
            smelt.prompt.win:on("text_changed", function()
                if not edited then
                    edited = true
                    smelt.prompt.set_text("changed")
                    smelt.prompt.set_cursor(2)
                end
            end)
        "#,
    ));
    app.type_char('x');
    assert_eq!(app.state().prompt_text, "changed");
    assert_eq!(app.prompt_cpos(), 2);
}

#[test]
fn typing_after_unfinished_prompt_click_uses_clicked_caret() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(r#"smelt.prompt.set_text("abcd")"#));
    let (row, column) = prompt_content_cell(&mut app);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row,
        column: column + 1,
        modifiers: KeyModifiers::empty(),
    })));
    assert_eq!(app.prompt_endpoint(), 1);

    app.type_text("X");

    assert_eq!(app.state().prompt_text, "aXbcd");
    assert_eq!(app.prompt_cpos(), 2);
    assert_eq!(app.prompt_endpoint(), 2);
    assert_eq!(app.ui_probe().capture(), None);
    assert!(!app.ui_probe().any_drag_active());
}

#[test]
fn focus_lost_cancels_stale_prompt_mouse_endpoint() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    let (row, column) = prompt_content_cell(&mut app);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row,
        column,
        modifiers: KeyModifiers::empty(),
    })));
    assert!(
        app.ui_probe().any_drag_active(),
        "mouse down staged a drag endpoint"
    );

    app.feed_one(SourceEvent::Term(Event::FocusLost));

    assert_eq!(app.ui_probe().capture(), None);
    assert!(!app.ui_probe().any_drag_active());
    assert_eq!(app.prompt_endpoint(), 0);
}

#[test]
fn terminal_focused_signal_follows_the_terminal() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        assert(smelt.signal.get("terminal_focused") == true)
        changes = {}
        smelt.signal.on("terminal_focused", function(focused) changes[#changes + 1] = tostring(focused) end)
        "#,
    )
    .unwrap();
    for event in [Event::FocusLost, Event::FocusLost, Event::FocusGained] {
        app.feed_one(SourceEvent::Term(event));
    }
    app.run_lua_result(
        r#"
        assert(table.concat(changes, " ") == "false true", table.concat(changes, " "))
        assert(smelt.signal.get("terminal_focused") == true)
        "#,
    )
    .unwrap();
}

#[test]
fn regaining_focus_keeps_a_clipped_kitty_image_resident() {
    use smelt_term::{kitty, Color, Grid, Style};

    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    let image = kitty::register_image(0x010203, "QUJDRA==".into(), 1, 2).unwrap();
    let uploads = |app: &mut TestApp| {
        let mut grid = Grid::new(40, 12);
        // Only the bottom row is visible at the top of the viewport.
        grid.as_mut_slice().set_image_symbol(
            0,
            0,
            &kitty::placeholder_row(1, 1),
            Style::new().fg(Color::Rgb { r: 1, g: 2, b: 3 }),
            &image,
        );
        let mut out = Vec::new();
        app.tui.ui.flush_frame(&mut out, grid).unwrap();
        out.windows(4).any(|bytes| bytes == b"a=T,")
    };
    app.feed_one(SourceEvent::Term(Event::FocusGained));
    assert!(uploads(&mut app));
    app.feed_one(SourceEvent::Term(Event::FocusLost));
    assert!(!uploads(&mut app));
    app.feed_one(SourceEvent::Term(Event::FocusGained));
    assert!(!uploads(&mut app));
}

#[test]
fn prompt_tips_follow_rebindings_and_skip_unbound_actions() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local tips = require("smelt.tips")
        local prompt = { scope = "prompt" }
        assert(tips._prompt_tip().key == "ctrl+enter / ctrl+q")
        smelt.keymap.unset("i", "<C-CR>", prompt)
        smelt.keymap.set("i", "<C-q>", "submit", prompt)
        smelt.keymap.set("i", "<F8>", "steer", prompt)
        assert(tips._prompt_tip().key == "f8")
        smelt.keymap.unset("i", "<F8>", prompt)
        assert(tips._prompt_tip().id == "enter.queue")
    "#,
    )
    .unwrap();
}

/// An app whose only tips are `a` and `b`, on a clock the test moves.
fn two_tip_app(home: &std::path::Path) -> TestApp {
    let mut app = TestApp::builder().with_runtime_home(home).build();
    app.run_lua_result(
        r#"
        for _, tip in ipairs(smelt.tips.list()) do smelt.tips.register(tip):remove() end
        smelt.tips.register({ id = "a", text = "tip a" })
        smelt.tips.register({ id = "b", text = "tip b" })
        _G.tip_clock = 0
        smelt.time.monotonic_ms = function() return _G.tip_clock end
        "#,
    )
    .unwrap();
    app
}

/// Keep the prompt's tip up for `ms`, then run a turn. Returns the tip's id.
fn show_tip_until_turn(app: &mut TestApp, ms: u64) -> String {
    let id = app
        .eval_lua(&format!(
            r#"
            local tips = require("smelt.tips")
            local function shown() return (tips._prompt_tip() or {{ id = "none" }}).id end
            local id = shown()
            _G.tip_clock = _G.tip_clock + {ms}
            assert(shown() == id, "the tip changed while shown")
            return id
            "#
        ))
        .unwrap();
    app.start_turn(1);
    assert!(app.finish_turn());
    id
}

#[test]
fn prompt_tips_show_least_read_first_and_retire_across_sessions() {
    let home = tempfile::tempdir().unwrap();
    let mut app = two_tip_app(home.path());
    let mut other = two_tip_app(home.path());

    assert_eq!(show_tip_until_turn(&mut app, 60_000), "a");
    assert_eq!(show_tip_until_turn(&mut other, 60_000), "b");
    for expected in ["a", "b", "none"] {
        assert_eq!(show_tip_until_turn(&mut app, 60_000), expected);
    }

    let mut restarted = two_tip_app(home.path());
    assert_eq!(show_tip_until_turn(&mut restarted, 60_000), "none");
    restarted
        .run_lua_result(r#"smelt.tips.register({ id = "c", text = "tip c" })"#)
        .unwrap();
    assert_eq!(show_tip_until_turn(&mut restarted, 60_000), "c");
}

#[test]
fn prompt_tips_count_as_read_only_when_up_long_enough_in_a_focused_terminal() {
    let home = tempfile::tempdir().unwrap();
    let mut app = two_tip_app(home.path());

    assert_eq!(show_tip_until_turn(&mut app, 500), "a");
    app.feed_one(SourceEvent::Term(Event::FocusLost));
    assert_eq!(show_tip_until_turn(&mut app, 60_000), "a");
    app.feed_one(SourceEvent::Term(Event::FocusGained));
    assert_eq!(show_tip_until_turn(&mut app, 60_000), "a");
    assert_eq!(show_tip_until_turn(&mut app, 60_000), "b");
}

#[test]
fn prompt_window_wraps_parser_output() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
        "x".repeat(200),
    )));
    app.render_silent();
    app.assert_ui_invariants();
}

#[test]
fn large_wrapped_paste_preserves_cursor_projection() {
    for (input, last_grapheme_bytes) in [
        ("x".repeat(65_535), 1),
        ("x".repeat(65_536), 1),
        ("x".repeat(65_537), 1),
        ("paste me".repeat(8192), 1),
        ("界".repeat(32_768), 3),
    ] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.set_terminal_size(100, 32);
        app.render_silent();
        let len = input.len();
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(input)));
        app.render_silent();
        assert_eq!(app.prompt_cpos(), len);
        app.press(KeyCode::Left);
        app.render_silent();
        assert_eq!(app.prompt_cpos(), len - last_grapheme_bytes);
        app.press(KeyCode::Right);
        app.render_silent();
        assert_eq!(app.prompt_cpos(), len);
    }
}

#[test]
fn pasted_prompt_unicode_renders_and_edits_by_grapheme() {
    let mut app = TestApp::builder().with_vim(false).build();
    let input = "e\u{301}👩\u{200d}💻9\u{fe0f}🇨🇦";
    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
        input.to_string(),
    )));

    assert_eq!(app.state().prompt_text, input);
    assert_eq!(app.prompt_cpos(), input.len());
    let frame = app.render_to_frame().text();
    for grapheme in ["e\u{301}", "👩\u{200d}💻", "9\u{fe0f}", "🇨🇦"] {
        assert!(frame.contains(grapheme), "frame: {frame}");
    }

    app.press(KeyCode::Left);
    app.press(KeyCode::Backspace);
    app.press(KeyCode::Delete);

    let expected = "e\u{301}👩\u{200d}💻";
    assert_eq!(app.state().prompt_text, expected);
    assert_eq!(app.prompt_cpos(), expected.len());
    let frame = app.render_to_frame().text();
    assert!(frame.contains("e\u{301}"), "frame: {frame}");
    assert!(frame.contains("👩\u{200d}💻"), "frame: {frame}");
}

#[test]
fn dropping_multiple_image_files_creates_multiple_attachments() {
    let mut app = TestApp::builder().with_vim(false).build();
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first image.png");
    let second = dir.path().join("second image.png");
    std::fs::write(&first, b"\x89PNG\r\n\x1a\nfirst").unwrap();
    std::fs::write(&second, b"\x89PNG\r\n\x1a\nsecond").unwrap();
    let first = first.to_string_lossy().replace(' ', "\\ ");
    let second = second.to_string_lossy().replace(' ', "\\ ");
    let dropped = format!("{first} {second}");

    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(dropped)));
    app.render_silent();

    assert_eq!(app.prompt_attachment_count(), 2);
    assert_eq!(
        app.state().prompt_text,
        format!(
            "{}{}",
            smelt_buffer::ATTACHMENT_MARKER,
            smelt_buffer::ATTACHMENT_MARKER
        )
    );
    let frame = app.render_to_frame().text();
    assert!(frame.contains("[first image.png]"), "frame: {frame}");
    assert!(frame.contains("[second image.png]"), "frame: {frame}");
}

#[test]
fn cursor_on_attachment_turns_its_label_into_the_cursor() {
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.type_text("ab");
        app.insert_attachment("img.png".into());
        app.type_text("cd");
        if vim {
            app.press(KeyCode::Esc);
        }
        // The pill is the attachment's accent, reversed.
        let accent = app.tui.ui.theme().get("SmeltAccent").fg;
        assert!(accent.is_some());
        let label_is_cursor = |app: &mut TestApp| {
            let (x, y) = app.screen_position("[img.png]").expect("label on screen");
            let frame = app.tui.ui.flushed_snapshot();
            let styles: Vec<_> = (x..x + 9).map(|col| frame.style_at(col, y)).collect();
            let pill = |style: &Option<_>| {
                style.is_some_and(|style: crate::smelt_edit::Style| {
                    style.reverse && style.fg == accent
                })
            };
            let all = styles.iter().all(pill);
            let none = !styles.iter().any(pill);
            assert!(all || none, "vim {vim}: label is one unit: {styles:?}");
            all
        };

        // Insert mode parks past "d"; Normal mode sits on it.
        let to_c = if vim { 1 } else { 2 };
        for _ in 0..to_c {
            app.press(KeyCode::Left);
        }
        assert!(!label_is_cursor(&mut app), "vim {vim}: cursor on c");
        app.press(KeyCode::Left);
        assert!(label_is_cursor(&mut app), "vim {vim}: cursor on label");
        app.press(KeyCode::Left);
        assert!(!label_is_cursor(&mut app), "vim {vim}: cursor on b");
        app.press(KeyCode::Right);
        assert!(label_is_cursor(&mut app), "vim {vim}: back on label");
        app.press(KeyCode::Right);
        assert!(!label_is_cursor(&mut app), "vim {vim}: past the label");
    }
}

#[test]
fn cursor_on_image_attachment_floats_its_picture_above_the_label() {
    let mut app = TestApp::builder().with_vim(false).build();
    let mut png = Vec::new();
    // 32x32 px covers 4x2 cells at the nominal 8x16 px cell.
    image::RgbaImage::from_pixel(32, 32, image::Rgba([255, 0, 0, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    app.type_text("see ");
    app.insert_image_attachment(
        "red.png".into(),
        protocol::image::data_url_from_bytes(&png, "image/png"),
    );
    app.type_text(" ok");
    app.render_silent();
    let baseline = app.tui.ui.overlay_count();
    let red = Some(crate::smelt_edit::Color::Rgb { r: 255, g: 0, b: 0 });
    // The picture fills the two rows right above the label, from its column.
    let picture_above_label = |app: &mut TestApp| {
        let (x, y) = app.screen_position("[red.png]").expect("label on screen");
        let frame = app.tui.ui.flushed_snapshot();
        (y - 2..y).all(|row| {
            frame.rows[usize::from(row)]
                .chars()
                .skip(usize::from(x))
                .take(4)
                .collect::<String>()
                == "▀▀▀▀"
                && (x..x + 4).all(|col| frame.style_at(col, row).is_some_and(|s| s.fg == red))
        })
    };

    for _ in 0..3 {
        app.press(KeyCode::Left);
    }
    app.render_silent();
    assert_eq!(
        app.tui.ui.overlay_count(),
        baseline,
        "cursor past the label"
    );
    assert!(!picture_above_label(&mut app));

    app.press(KeyCode::Left);
    app.render_silent();
    assert_eq!(app.tui.ui.overlay_count(), baseline + 1);
    assert!(picture_above_label(&mut app), "preview sits on the label");

    app.press(KeyCode::Left);
    app.render_silent();
    assert_eq!(
        app.tui.ui.overlay_count(),
        baseline,
        "cursor left the label"
    );
    assert!(!picture_above_label(&mut app));

    // Pressing the mouse elsewhere closes it at once, not on release.
    app.press(KeyCode::Right);
    app.render_silent();
    assert!(picture_above_label(&mut app));
    let (x, y) = app.screen_position("[red.png]").unwrap();
    let left = crossterm::event::MouseButton::Left;
    app.mouse(crossterm::event::MouseEventKind::Down(left), (x + 10, y));
    assert_eq!(app.tui.ui.overlay_count(), baseline, "closed on press");
    assert!(!picture_above_label(&mut app));
    app.mouse(crossterm::event::MouseEventKind::Up(left), (x + 10, y));
    assert_eq!(app.tui.ui.overlay_count(), baseline);
}

#[test]
fn pasted_missing_image_path_stays_text() {
    let mut app = TestApp::builder().with_vim(false).build();
    let dir = tempfile::tempdir().unwrap();
    let text = dir.path().join("missing.png").to_string_lossy().to_string();

    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
        text.clone(),
    )));
    app.render_silent();

    assert_eq!(app.state().prompt_text, text);
    let prompt = app.ui_probe().buf(crate::app::PROMPT_EDIT_BUF).unwrap();
    assert!(prompt.attachments.is_empty());
}

#[test]
fn pasted_http_image_url_stays_text() {
    let mut app = TestApp::builder().with_vim(false).build();
    let url = "https://example.com/image.png".to_string();

    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
        url.clone(),
    )));
    app.render_silent();

    assert_eq!(app.state().prompt_text, url);
    let prompt = app.ui_probe().buf(crate::app::PROMPT_EDIT_BUF).unwrap();
    assert!(prompt.attachments.is_empty());
}

#[test]
fn prompt_block_takes_a_background_and_drops_its_rules() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 12);
    assert!(app.run_lua(
        r#"
        for _, win in ipairs({ smelt.prompt.top.win, smelt.prompt.win, smelt.prompt.bottom.win }) do
          win:configure({ style = "SmeltUserBg" })
        end
        smelt.prompt.top:configure({ layout = "strip" })
        smelt.prompt.bottom:configure({ layout = "strip" })
        "#,
    ));
    app.type_text("hello");
    let frame = app.render_to_frame();
    let text = frame.text();
    assert!(!text.contains('─'), "strip bars draw no rule\n{text}");
    let status = frame.rows.len() - 1;
    let (top, prompt, bottom, aux) = (status - 3, status - 2, status - 1, status - 4);
    assert!(frame.rows[prompt].contains("hello"), "{text}");
    assert!(frame.rows[top].contains("test/test-model"), "{text}");
    let bg = frame.styles[prompt][30].bg;
    assert!(bg.is_some(), "the prompt row takes SmeltUserBg");
    assert_eq!(
        frame.styles[prompt][2].bg, bg,
        "typed text sits on the block\n{text}"
    );
    for row in [top, prompt, bottom] {
        for col in [0, 59] {
            assert_eq!(frame.styles[row][col].bg, bg, "row {row} col {col}\n{text}");
        }
    }
    assert_ne!(
        frame.styles[aux][30].bg, bg,
        "the aux row stays outside the block"
    );

    assert!(app.run_lua(
        r#"
        smelt.prompt.top:reset("layout")
        smelt.prompt.bottom:reset("layout")
        "#,
    ));
    let text = app.render_to_frame().text();
    assert!(
        text.contains('─'),
        "`false` restores the default rule\n{text}"
    );
}

#[test]
fn hidden_prompt_bars_leave_a_one_row_prompt() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 12);
    let before = app.render_to_frame();
    assert!(app.run_lua(
        r#"
        smelt.prompt.top:configure({ visible = false })
        smelt.prompt.bottom:configure({ visible = false })
        "#,
    ));
    app.type_text("hello");
    let frame = app.render_to_frame();
    let text = frame.text();
    let status = frame.rows.len() - 1;
    assert!(frame.rows[status - 1].contains("hello"), "{text}");
    assert!(!text.contains('─'), "{text}");
    assert!(!text.contains("test/test-model"), "{text}");
    assert!(before.text().contains("test/test-model"));
    assert!(!app
        .eval_lua::<bool>("return smelt.prompt.top:config().visible")
        .unwrap());

    assert!(app.run_lua(r#"smelt.prompt.top:configure({ visible = true })"#));
    let frame = app.render_to_frame();
    let status = frame.rows.len() - 1;
    assert!(frame.rows[status - 1].contains("hello"), "{}", frame.text());
    assert!(
        frame.rows[status - 2].contains("test/test-model"),
        "{}",
        frame.text()
    );
}

#[test]
fn bar_configure_rejects_unknown_keys_and_layouts() {
    let mut app = TestApp::builder().build();
    let err = |app: &mut TestApp, call: &str| {
        app.eval_lua::<String>(&format!(
            "local ok, err = pcall({call}); assert(not ok); return tostring(err)"
        ))
        .unwrap()
    };
    let unknown = err(
        &mut app,
        "smelt.statusline.configure, smelt.statusline, { nope = 1 }",
    );
    assert!(
        unknown.contains("smelt.statusline:configure: unknown key `nope`"),
        "{unknown}"
    );
    let layout = err(
        &mut app,
        r#"smelt.headerline.configure, smelt.headerline, { layout = "grid" }"#,
    );
    assert!(
        layout.contains(r#"layout must be "strip" or "rule""#),
        "{layout}"
    );
}

#[test]
fn statusline_built_ins_are_separate_sources() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 12);
    let names = app
        .eval_lua::<String>(
            r#"
            local names = {}
            for _, name in ipairs({ "slug", "vim_mode", "mode", "tps", "permission",
                "keymap", "procs", "vim_pending", "cursor" }) do
              if smelt.statusline:builtin(name) then names[#names + 1] = name end
            end
            return table.concat(names, ",")
            "#,
        )
        .unwrap();
    assert_eq!(
        names,
        "slug,vim_mode,mode,tps,permission,keymap,procs,vim_pending,cursor"
    );
    let status = |app: &mut TestApp| {
        let frame = app.render_to_frame();
        frame.rows[frame.rows.len() - 1].clone()
    };
    assert!(status(&mut app).contains("read"));
    assert!(app.run_lua(r#"smelt.statusline:remove("mode")"#));
    assert!(!status(&mut app).contains("read"));
    assert!(app.run_lua(
        r#"
        smelt.statusline:clear()
        smelt.statusline:add("only", function() return { text = "only-item" } end)
        "#,
    ));
    let row = status(&mut app);
    assert_eq!(row.trim(), "only-item", "{row}");
}

#[test]
fn rewind_to_slash_text_then_enter_closes_picker() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"smelt.cmd.register("rwcmd", function() end, { description = "rewind regression" })"#
    ));
    app.start_submitted_turn("/rwcmd");
    app.cancel();
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_lua_dialog();
    app.press(KeyCode::Up);
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    app.wait_for_rewind();
    app.render();
    assert_eq!(app.state().prompt_text, "/rwcmd");
    assert!(
        app.has_pickers(),
        "restored slash text should open the picker"
    );

    app.press(KeyCode::Enter);
    app.feed_one(SourceEvent::LuaWakeup);
    app.render();
    assert!(!app.has_pickers(), "Enter must close the picker");
}

#[test]
fn vim_gg_reveals_top_of_prompt_scrolled_to_bottom() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.render_silent();
    let text = (0..60)
        .map(|i| format!("line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(text)));
    app.render_silent();
    let last_line = app.screen_position("line 59").expect("last line painted");
    app.mouse(crossterm::event::MouseEventKind::ScrollDown, last_line);
    app.render_silent();
    assert!(!app.tui.prompt_win().is_following_tail());

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char('g'));
    app.press(KeyCode::Char('g'));
    app.render_silent();

    assert_eq!(app.tui.prompt_win().scroll_top(), 0);
    assert!(app.screen_position("line 00").is_some());
    assert!(app.screen_position("line 59").is_none());
}

fn steered_text(app: &TestApp) -> Option<String> {
    app.actions().iter().find_map(|action| match action {
        Action::EngineSend(cmd) => match cmd.as_ref() {
            protocol::UiCommand::Steer { input, .. } => {
                Some(input.provider_content().text_content().into_owned())
            }
            _ => None,
        },
        _ => None,
    })
}

#[test]
fn prompt_scope_bindings_can_swap_queue_and_steer_keys() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        smelt.keymap.set("i", "<C-q>", "submit", { scope = "prompt" })
        smelt.keymap.set("i", "<M-CR>", "steer", { scope = "prompt" })
        "#
    ));
    app.start_turn(1);
    app.drain_engine_sends();

    app.type_text("for next turn");
    app.clear_actions();
    app.press_mod(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert_eq!(steered_text(&app), None);
    assert_eq!(app.queued_request_count(), 0);
    assert_eq!(app.state().prompt_text, "");

    app.type_text("change course");
    app.clear_actions();
    app.press_mod(KeyCode::Enter, KeyModifiers::ALT);
    assert_eq!(steered_text(&app).as_deref(), Some("change course"));
    assert_eq!(app.queued_request_count(), 1);
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn lua_steer_on_empty_prompt_leaves_queue_alone() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.drain_engine_sends();
    app.push_queued_message("follow up".to_string());
    app.clear_actions();

    assert!(app.run_lua("smelt.prompt.steer()"));

    assert_eq!(steered_text(&app), None);
    assert_eq!(app.queued_request_count(), 0);
    assert!(!app.queue_is_empty());
    assert!(app.agent_running());
}

#[test]
fn lua_steer_while_idle_starts_turn() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua(r#"smelt.prompt.steer("start here")"#));
    app.wait_for_turn_dispatch();

    assert!(app.agent_running());
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn queued_prompt_notifications_keep_their_own_text() {
    let mut app = TestApp::builder().with_vim(false).build();
    let edit = |app: &mut TestApp, c| {
        let buf = app.tui.ui.buf_mut(crate::app::PROMPT_EDIT_BUF).unwrap();
        let end = buf.source().len();
        buf.text_mut().insert(end, c);
        app.tui.queue_prompt_text_changed_if_dirty().unwrap().0
    };
    let first = edit(&mut app, '世');
    let second = edit(&mut app, '界');
    assert_eq!(first.as_str(), "世");
    assert_eq!(second.as_str(), "世界");
}

#[test]
fn unchanged_prompt_notifications_do_not_copy_source() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.feed_one(SourceEvent::Term(Event::Paste("x".repeat(1_048_576))));
    let before = smelt_perf::alloc::thread_snapshot();
    for _ in 0..3 {
        assert!(app.tui.queue_prompt_text_changed_if_dirty().is_none());
    }
    let allocated = smelt_perf::alloc::thread_snapshot()
        .1
        .saturating_sub(before.1);
    assert_eq!(allocated, 0);

    let buf = app.tui.ui.buf_mut(crate::app::PROMPT_EDIT_BUF).unwrap();
    let end = buf.source().len();
    buf.text_mut().insert(end, 'x');
    buf.text_mut().replace_range(end..end + 1, "");
    assert!(app.tui.queue_prompt_text_changed_if_dirty().is_none());
}

#[test]
fn prompt_tail_edit_has_bounded_projection_allocations() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(120, 40);
    app.feed_one(SourceEvent::Term(Event::Paste(
        "line of payload\n".repeat(65536),
    )));
    app.render_silent();
    for _ in 0..3 {
        app.type_char('x');
        // The edit's Lua handlers copy the prompt; they are not the frame's.
        app.settle_lua();
        let before = smelt_perf::alloc::thread_snapshot();
        app.render_silent();
        let allocated = smelt_perf::alloc::thread_snapshot()
            .1
            .saturating_sub(before.1);
        assert!(
            allocated < 1_000_000,
            "tail-edit frame allocated {allocated} bytes"
        );
        assert_eq!(app.prompt_cpos(), app.tui.prompt_buf().source().len());
        assert_eq!(app.tui.prompt_buf().last_line_edit().unwrap().start, 65536);
    }
}

/// Decoder-to-application paste workload, excluding OS reads and channels.
/// Each stage should grow at most linearly with the payload.
#[test]
#[ignore = "timed benchmark: cargo xtask bench paste"]
fn prompt_paste_benchmark() {
    let sizes: Vec<usize> = std::env::var("SMELT_PASTE_BENCH_SIZES")
        .unwrap_or_else(|_| "65536,262144,1048576".into())
        .split(',')
        .map(|size| size.trim().parse().expect("SMELT_PASTE_BENCH_SIZES"))
        .collect();
    assert!(
        !sizes.is_empty()
            && sizes.iter().all(|&size| size > 0)
            && sizes.windows(2).all(|pair| pair[0] < pair[1]),
        "SMELT_PASTE_BENCH_SIZES must contain positive, strictly increasing sizes"
    );
    const RUNS: usize = 10;
    const STAGES: [&str; 8] = [
        "parse",
        "insert",
        "frame",
        "idle_frame",
        "key",
        "key_frame",
        "submit",
        "submit_frame",
    ];
    for &size in &sizes {
        let mut payload = String::with_capacity(size + 64);
        let mut line = 0;
        while payload.len() < size {
            payload.push_str(&format!(
                "    let value_{line} = compute({line}, \"payload\"); // line {line}\n"
            ));
            line += 1;
        }
        payload.truncate(size);
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(payload.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");

        let run = || {
            let mut app = TestApp::builder().with_vim(false).build();
            app.set_terminal_size(120, 40);
            app.render_to_frame();

            let start = std::time::Instant::now();
            let mut parser = crate::term_input::Parser::new();
            let mut events = Vec::new();
            for chunk in bytes.chunks(1024) {
                events.extend(parser.advance(chunk));
            }
            let parse = start.elapsed();
            assert!(matches!(events.as_slice(), [Event::Paste(text)] if text == &payload));

            let start = std::time::Instant::now();
            for event in events {
                app.feed_one(SourceEvent::Term(event));
            }
            let insert = start.elapsed();

            let start = std::time::Instant::now();
            app.render_to_frame();
            let frame = start.elapsed();

            let start = std::time::Instant::now();
            app.render_to_frame();
            let idle_frame = start.elapsed();

            let start = std::time::Instant::now();
            app.type_char('x');
            let key = start.elapsed();

            let start = std::time::Instant::now();
            app.render_to_frame();
            let key_frame = start.elapsed();

            assert_eq!(app.prompt_cpos(), size + 1);

            let start = std::time::Instant::now();
            app.press(KeyCode::Enter);
            let submit = start.elapsed();

            let start = std::time::Instant::now();
            app.render_to_frame();
            let submit_frame = start.elapsed();
            let submitted = app.actions().iter().find_map(|action| match action {
                Action::EngineSend(command) => match command.as_ref() {
                    protocol::UiCommand::StartTurn(turn) => match &turn.input {
                        protocol::StartTurnInput::User { content, .. } => {
                            Some(content.text_content())
                        }
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            });
            assert_eq!(submitted.as_deref(), Some(format!("{payload}x").as_str()));

            [
                parse,
                insert,
                frame,
                idle_frame,
                key,
                key_frame,
                submit,
                submit_frame,
            ]
        };
        run();
        let samples: Vec<_> = (0..RUNS).map(|_| run()).collect();
        let case = format!("{}kib", size >> 10);
        for (stage, name) in STAGES.iter().enumerate() {
            let times: Vec<_> = samples.iter().map(|sample| sample[stage]).collect();
            smelt_test_support::bench::record_durations("paste", &case, name, &times);
        }
    }
}

#[test]
fn delete_on_attachment_label_removes_the_attachment() {
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.type_text("ab");
        app.insert_attachment("img.png".into());
        app.type_text("cd");
        if vim {
            app.press(KeyCode::Esc);
        }
        let to_label = if vim { 2 } else { 3 };
        for _ in 0..to_label {
            app.press(KeyCode::Left);
        }
        app.press(KeyCode::Delete);
        assert_eq!(app.prompt_source(), "abcd", "vim {vim}");
        assert_eq!(app.prompt_attachment_count(), 0, "vim {vim}");
        assert_eq!(app.prompt_cpos(), 2, "vim {vim}");
    }
}

#[test]
fn cut_attachment_pastes_back_as_an_attachment() {
    let marker = smelt_buffer::ATTACHMENT_MARKER;
    // Vim: `x` on the label, then `$p` puts the image at the end.
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("ab");
    app.insert_attachment("img.png".into());
    app.type_text("cd");
    app.press(KeyCode::Esc);
    app.press(KeyCode::Left);
    app.press(KeyCode::Left);
    app.type_text("x");
    assert_eq!(app.prompt_source(), "abcd");
    app.type_text("$p");
    assert_eq!(app.prompt_source(), format!("abcd{marker}"));
    assert_eq!(app.prompt_attachment_count(), 1);
    assert!(app.render_to_frame().text().contains("abcd[img.png]"));

    // Emacs: `C-k` from the label, then `C-y` at the start.
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("ab");
    app.insert_attachment("img.png".into());
    app.type_text("cd");
    for _ in 0..3 {
        app.press(KeyCode::Left);
    }
    app.press_mod(KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), "ab");
    app.press_mod(KeyCode::Char('a'), KeyModifiers::CONTROL);
    app.press_mod(KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), format!("{marker}cdab"));
    assert_eq!(app.prompt_attachment_count(), 1);
}

#[test]
fn history_browse_returns_the_draft_with_its_images() {
    let marker = crate::input::ATTACHMENT_MARKER;
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.push_history_entry("older prompt".into());
        app.type_text("look ");
        app.insert_image_attachment("shot.png".into(), "data:image/png;base64,SHOT".into());

        if vim {
            app.press(KeyCode::Esc);
            app.type_char('k');
        } else {
            app.press(KeyCode::Up);
        }
        assert_eq!(app.state().prompt_text, "older prompt", "vim={vim}");
        assert_eq!(app.prompt_attachment_count(), 0, "vim={vim}");

        if vim {
            app.type_char('j');
            app.type_char('i');
        } else {
            app.press(KeyCode::Down);
        }
        assert_eq!(
            app.state().prompt_text,
            format!("look {marker}"),
            "vim={vim}"
        );
        assert_eq!(app.prompt_attachment_count(), 1, "vim={vim}");

        app.press(KeyCode::Enter);
        let frame = app.render_to_frame().text();
        assert!(frame.contains("look [shot.png]"), "vim={vim}:\n{frame}");
        app.assert_invariants();
    }
}

#[test]
fn quitting_takes_a_second_request_while_a_quit_check_has_a_reason() {
    let quit_command = |app: &mut TestApp| {
        app.type_text("/quit");
        app.press(KeyCode::Enter);
    };
    let ctrl_c = |app: &mut TestApp| app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let quits = |app: &TestApp| app.quit_requested() || app.state().pending_quit;
    for request in [&quit_command as &dyn Fn(&mut TestApp), &ctrl_c] {
        let mut app = TestApp::builder().build();
        app.run_lua_result(r#"smelt.quit_check("tests", function() return "tests running" end)"#)
            .unwrap();
        request(&mut app);
        assert!(!quits(&app));
        let frame = app.render_to_frame().text();
        assert!(
            frame.contains("tests running · ctrl+c again to quit"),
            "{frame}"
        );
        request(&mut app);
        assert!(quits(&app));

        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            smelt.quit_check("tests", function() return "tests running" end)
            smelt.quit_check("tests", nil)
            "#,
        )
        .unwrap();
        request(&mut app);
        assert!(quits(&app));
    }
}

#[test]
fn ctrl_c_stops_the_turn_of_a_message_sent_after_a_quit_request() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(r#"smelt.quit_check("tests", function() return "tests running" end)"#)
        .unwrap();
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.type_text("go on");
    app.press(KeyCode::Enter);
    assert!(app.state().agent_running);
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!app.quit_requested() && !app.state().pending_quit);
    assert!(!app.state().agent_running);
}

#[test]
fn stash_and_unstash_keep_the_prompt_images() {
    let marker = crate::input::ATTACHMENT_MARKER;
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("look ");
    app.insert_image_attachment("shot.png".into(), "data:image/png;base64,SHOT".into());

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(app.state().prompt_text, "");
    assert_eq!(app.prompt_attachment_count(), 0);

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(app.state().prompt_text, format!("look {marker}"));
    assert_eq!(app.prompt_attachment_count(), 1);

    app.press(KeyCode::Enter);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("look [shot.png]"), "{frame}");
    app.assert_invariants();
}

#[test]
fn ctrl_r_recalls_multiline_prompt_beyond_initial_results() {
    let mut app = TestApp::builder().with_vim(false).build();
    let original = "  résumé of rare cases  \nrare needle\n";
    app.push_history_entry(original.into());
    for i in 0..501 {
        app.push_history_entry(format!("recent {i}"));
    }
    app.type_text("needle rare");
    app.press_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
    app.settle_lua();
    let frame = app.render_to_frame();
    let (row, col) = frame
        .rows
        .iter()
        .enumerate()
        .find_map(|(row, text)| text.find("rare needle").map(|col| (row, col)))
        .unwrap_or_else(|| panic!("{}", frame.text()));
    assert_ne!(frame.styles[row][col].bold, frame.styles[row][col + 4].bold);
    assert_eq!(frame.styles[row][col].bold, frame.styles[row][col + 5].bold);
    app.press(KeyCode::Enter);
    app.settle_lua();
    assert_eq!(app.state().prompt_text, original);
}

#[test]
fn ctrl_r_keeps_a_late_abbreviation_visible_and_restores_the_full_prompt() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(36, 16);
    let prompt = "look at the changes since the previous commit";
    app.push_history_entry(prompt.into());
    app.push_history_entry("create more items today".into());
    app.type_text("cmit");
    app.press_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
    app.settle_lua();
    let frame = app.render_to_frame();
    assert!(!frame.text().contains("create more"), "{}", frame.text());
    let row = frame
        .rows
        .iter()
        .position(|s| s.contains("commit"))
        .unwrap_or_else(|| panic!("{}", frame.text()));
    let col = frame.rows[row]
        .split_once("commit")
        .unwrap()
        .0
        .chars()
        .count();
    assert_ne!(frame.styles[row][col - 1].bold, frame.styles[row][col].bold);
    assert_eq!(frame.styles[row][col].bold, frame.styles[row][col + 5].bold);
    app.press(KeyCode::Tab);
    assert_eq!(app.state().prompt_text, prompt);
}

#[test]
fn lua_history_entries_and_search_return_sequences() {
    let mut app = TestApp::builder().build();
    app.push_history_entry("first prompt".into());
    app.push_history_entry("older bun prompt".into());
    app.push_history_entry("newer bun prompt".into());
    app.push_history_entry("second search target".into());

    assert!(app.run_lua(
        r#"
            local entries = smelt.prompt.history.entries()
            assert(#entries >= 2)
            assert(entries[#entries] == "second search target")
            local matches = smelt.prompt.history.search("target")
            assert(#matches == 1)
            assert(entries[matches[1]] == "second search target")
            local bun_matches = smelt.prompt.history.search("bun")
            assert(#bun_matches == 2)
            assert(entries[bun_matches[1]] == "newer bun prompt")
            assert(#smelt.prompt.history.search("", 2) == 2)
        "#,
    ));
}

#[test]
fn typing_renders_while_history_lookup_is_pending() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.push_history_entry("check history".into());
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let ui = std::thread::current().id();
    app.tui.prompt.history.before_next_lookup(move || {
        assert_ne!(std::thread::current().id(), ui);
        started.send(()).unwrap();
        resume
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .unwrap();
    });
    app.run_lua_result(
        r#"smelt.spawn(function()
            _G.hits = smelt.prompt.history.continuations("check ")
        end)"#,
    )
    .unwrap();
    app.drive_lua_tasks_once();
    waiting
        .recv_timeout(smelt_test_support::wait::WATCHDOG)
        .unwrap();
    app.type_text("next draft");
    assert!(app.render_unsettled_silent().text().contains("next draft"));
    assert!(app.eval_lua::<bool>("return hits == nil").unwrap());
    release.send(()).unwrap();
    app.drive_lua_tasks();
    assert_eq!(
        app.eval_lua::<String>("return hits[1]").unwrap(),
        "check history"
    );
}

#[test]
fn lua_history_continuations_rank_distinct_prefixes_off_thread() {
    let mut app = TestApp::builder().build();
    for entry in [
        "run tests",
        "RUN   Tests",
        "run tasks",
        "run tools",
        "run this much longer command",
        "run two\nlines",
        "please run tests",
        "run t",
    ] {
        app.push_history_entry(entry.into());
    }
    assert!(app.run_lua(
        r#"smelt.spawn(function()
            local complete = smelt.prompt.history.continuations
            _G.hits = complete("  Run  T", { max_bytes = 12 })
            _G.top = complete("run t", { limit = 1 })
            _G.none = complete("run t ")
        end)"#,
    ));
    app.drive_lua_tasks();
    assert!(app.run_lua(
        r#"
        assert(table.concat(hits, ",") == "RUN   Tests,run tools,run tasks")
        assert(#top == 1 and top[1] == "RUN   Tests")
        assert(#none == 0)
        "#,
    ));
}

#[test]
fn autocomplete_plugin_suggests_words_learned_from_history() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 24);
    for entry in ["please run the tests", "run the tests again", "now ship it"] {
        app.push_history_entry(entry.into());
    }
    assert!(app.run_lua(r#"require("smelt.plugins.autocomplete")"#));

    app.type_text("please run the te");
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("please run the tests"), "{frame}");
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "please run the tests");

    for entry in ["ok now ship it", "now ship it today"] {
        app.push_history_entry(entry.into());
    }
    assert!(app.run_lua(r#"smelt.prompt.set_text("")"#));
    app.type_text("now ship ");
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("now ship it"), "{frame}");
    assert_eq!(app.prompt_source(), "now ship ");

    assert!(app.run_lua(r#"smelt.prompt.set_text("")"#));
    app.type_text("/ple");
    app.drive_lua_tasks();
    assert_eq!(
        app.eval_lua::<bool>("return smelt.signal.get('prompt_suggestion')"),
        Ok(false)
    );
}

#[test]
fn autocomplete_sources_use_first_match_without_loading_history_or_transcript() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local ac = require('smelt.plugins.autocomplete')
        _G.reads = 0
        smelt.prompt.history.complete = function() reads = reads + 1 end
        smelt.transcript.references = function() reads = reads + 1; return {} end
        ac.setup({ sources = {
          function(text, cursor)
            if text == 'lgt' and cursor == #text then return { text = 'looks good to me' } end
          end,
          ac.words({ 'Kubernetes', 'Kubernetes', 'PostgreSQL', 'Postman', 'café', 'lgtest' }),
          ac.phrases({ 'please run the tests' }),
        } })
    "#,
    )
    .unwrap();
    app.fire_launch_ready();
    for (prefix, expected) in [
        ("lgt", "looks good to me"),
        ("deploy kube", "deploy Kubernetes"),
        ("try Postg", "try PostgreSQL"),
        ("visit caf", "visit café"),
        ("please ru", "please run the tests"),
    ] {
        app.run_lua_result("smelt.prompt.set_text('')").unwrap();
        app.type_text(prefix);
        app.drive_lua_tasks();
        app.press(KeyCode::Tab);
        assert_eq!(app.prompt_source(), expected);
    }
    app.run_lua_result("smelt.prompt.set_text('try Post')")
        .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(reads == 0 and not smelt.signal.get('prompt_suggestion'))")
        .unwrap();
}

#[test]
fn standalone_reference_sources_keep_independent_indexes() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.push_transcript_block(smelt_core::Block::Text {
        content: "See `src/first.rs` and `src/second.rs`.".into(),
    });
    app.run_lua_result(
        r#"
        local sources = require('smelt.completers.sources')
        _G.first = sources.references({include = function(r) return r.path == 'src/first.rs' end})
        _G.second = sources.references({include = function(r) return r.path == 'src/second.rs' end})
        _G.first_reg = smelt.prompt.register_inline_completer(first)
        _G.second_reg = smelt.prompt.register_inline_completer(second)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result(
        r#"
        assert(first.inline('src/', 4).text == 'src/first.rs')
        assert(second.inline('src/', 4).text == 'src/second.rs')
        first_reg:remove()
        smelt.prompt.set_text('src/')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "src/second.rs");
}

#[test]
fn standalone_reference_removal_stops_reads_and_detaches_picker() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local sources = require('smelt.completers.sources')
        _G.reads = 0
        smelt.transcript.references = function()
          reads = reads + 1
          return { { kind = 'name', text = 'docs.md', source = 'assistant' },
                   { kind = 'name', text = 'docs.txt', source = 'assistant' } }
        end
        _G.refs = smelt.prompt.register_inline_completer(sources.references())
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.type_text("open docs.");
    app.press(KeyCode::Tab);
    app.run_lua_result(
        "assert(smelt.prompt.is_modal()); refs:remove(); assert(not smelt.prompt.is_modal())",
    )
    .unwrap();
    app.publish_turn_end_for_probe();
    app.drive_lua_tasks();
    app.run_lua_result("assert(reads == 1)").unwrap();
}

#[test]
fn autocomplete_rolls_back_failed_setup_and_detaches_once() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local ac = require('smelt.plugins.autocomplete')
        local removed = 0
        local spec = {
          inline = function(text) return { text = text .. ' kept' } end,
          attach = function() return smelt.reg.new(function() removed = removed + 1 end) end,
        }
        ac.setup({ sources = {spec} })
        assert(not pcall(ac.setup, { sources = {spec, {}} }))
        assert(removed == 1)
        _G.cleanup = function()
          ac.setup({ sources = {} })
          ac.setup({ sources = {} })
          assert(removed == 2)
        end
    "#,
    )
    .unwrap();
    app.type_text("original");
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "original kept");
    app.run_lua_result("cleanup()").unwrap();
}

#[test]
fn autocomplete_predict_adapts_prose_tokens_to_partial_suggestions() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local ac = require('smelt.plugins.autocomplete')
        local words = smelt.text.prose_words("“Café,” don't src/lib.rs showSidebar 42 Café!")
        assert(table.concat(words, ' ') == "Café don't Café")
        local function predict(text)
          local tokens = smelt.text.prose_words(text)
          if tokens[1] == 'review' then return {suffix = 'the changes', confidence = 0.8} end
        end
        local strict = ac.predict(predict, { min_confidence = 0.9 })
        assert(not strict.inline('review ', 7))
        ac.setup({ sources = { ac.predict(predict, { min_confidence = 0.8 }) } })
        smelt.prompt.set_text('review ')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.press_mod(KeyCode::Right, KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), "review the");
}

#[test]
fn local_word_models_learn_independently_and_work_as_inline_sources() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local sources = require('smelt.completers.sources')
        local model = smelt.text.word_model()
        model:observe('deploy staging')
        assert(not model:complete('deploy st'))
        model:observe('deploy staging')
        local hit = assert(model:complete('deploy st'))
        assert(hit.suffix == 'aging' and hit.confidence > 0 and hit.confidence <= 1)
        assert(not smelt.text.word_model():complete('deploy st'))
        smelt.prompt.register_inline_completer(sources.model(model))
        smelt.prompt.set_text('deploy st')
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "deploy staging");
}

#[test]
fn autocomplete_setup_preserves_provider_priority_and_unrelated_previews() {
    let mut app = TestApp::builder().with_vim(false).build();
    for entry in ["run the tests", "run the tests again"] {
        app.push_history_entry(entry.into());
    }
    app.run_lua_result(r#"
        local ac = require('smelt.plugins.autocomplete')
        smelt.prompt.register_inline_completer({ inline = function(text) return { text = text .. 'fallback' } end })
        smelt.prompt.suggest({ text = 'unrelated' })
        ac.setup({ sources = { ac.history() } })
        assert(smelt.prompt.accept_suggestion() and smelt.prompt.text() == 'unrelated')
        smelt.prompt.set_text('run the te')
    "#).unwrap();
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "run the tests");
}

#[test]
fn autocomplete_accepts_a_phrase_or_just_its_first_word() {
    let mut app = TestApp::builder().with_vim(false).build();
    for p in [
        "commit and push",
        "please commit and push",
        "now commit and push",
    ] {
        app.push_history_entry(p.into());
    }
    app.type_text("c");
    app.drive_lua_tasks();
    assert!(app.run_lua(
        r#"
        assert(not smelt.signal.get("prompt_suggestion"))
        require("smelt.plugins.autocomplete")
        smelt.prompt.set_text("co")
    "#
    ));
    app.drive_lua_tasks();
    app.press_mod(KeyCode::Right, KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), "commit");
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "commit and push");
}

#[test]
fn autocomplete_recalls_only_recent_assistant_references() {
    let mut app = TestApp::builder().with_vim(false).build();
    for text in [
        "Old `old/path.rs`",
        "See `src/café.rs:42:3` or `readConfig` and `read_file`. \
         Also `db/20260318_create_index.sql:12-18` and `read_configuration_from_environment`.",
        "[Guide](https://example.org/guide) and dev@example.org",
        "Use `ferrite`. Skip https://other.test/page?private=1, https://fragment.test/page#section and https://a:b@private.test/guide",
    ] {
        app.push_transcript_block(smelt_core::Block::Text { content: text.into() });
    }
    app.run_lua_result(r#"require('smelt.plugins.autocomplete')"#)
        .unwrap();
    app.publish_turn_end_for_probe();
    for (typed, want) in [
        ("see src/ca", "see src/café.rs"),
        ("edit café.", "edit café.rs"),
        ("use readC", "use readConfig"),
        ("use read_f", "use read_file"),
        ("use read_conf", "use read_configuration_from_environment"),
        ("see db/2026", "see db/20260318_create_index.sql"),
        ("see `fer", "see `ferrite"),
        ("docs https://exa", "docs https://example.org/guide"),
        ("see example.", "see example.org"),
        ("mail dev@", "mail dev@example.org"),
    ] {
        app.run_lua_result("smelt.prompt.set_text('')").unwrap();
        app.type_text(typed);
        app.drive_lua_tasks();
        app.press(KeyCode::Tab);
        assert_eq!(app.prompt_source(), want, "{typed}");
    }
    for text in [
        "old/pa",
        "fer",
        "dev",
        "https://other.te",
        "https://fragment.te",
        "https://a:",
        "read",
    ] {
        app.run_lua_result("smelt.prompt.set_text('')").unwrap();
        app.type_text(text);
        app.drive_lua_tasks();
        assert_eq!(
            app.eval_lua::<bool>("return smelt.signal.get('prompt_suggestion')"),
            Ok(false),
            "{text}"
        );
    }
}

#[test]
fn references_from_text_and_completed_tool_fields_share_one_shape() {
    use smelt_transcript::transcript_model::{ToolOutput, ToolStatus};
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local text = 'é `dir/café.rs:12:5`'
        local r = smelt.text.references(text, { format = 'markdown' })[1]
        assert(r.path == 'dir/café.rs' and r.line == 12 and r.column == 5 and r.inline_code)
        assert(text:sub(r.start_byte + 1, r.end_byte) == r.text and not r.source)
        require('smelt.plugins.autocomplete')
    "#,
    )
    .unwrap();
    let id = app.start_tool(
        "call".into(),
        "example".into(),
        protocol::StyledLines::from_plain("Read docs/guide.md"),
        [
            ("path".into(), serde_json::json!("source/My Module")),
            ("content".into(), serde_json::json!("hidden/secret.rs")),
        ]
        .into(),
    );
    app.run_lua_result(
        r#"
        smelt.spawn(function()
          _G.count = #assert(smelt.transcript.references({ sources = { 'tool_argument' } }))
        end)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(count == 0)").unwrap();
    app.finish_tool(
        id,
        ToolStatus::Ok,
        Some(Box::new(ToolOutput::new(
            format!(
                "{}/truncated.rs\noutput/report.txt:3 dev@private.example",
                "α".repeat(10000)
            ),
            false,
            None,
        ))),
        None,
    );
    app.publish_turn_end_for_probe();
    app.run_lua_result(
        r#"
        smelt.spawn(function()
          assert(#assert(smelt.transcript.references()) == 0)
          _G.refs = assert(smelt.transcript.references({
            sources = { 'tool_summary', 'tool_argument', 'tool_output' }, kinds = { 'path' }
          }))
        end)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result(
        r#"
        assert(#refs == 3 and refs[1].tool == 'example')
        assert(refs[1].source == 'tool_summary' and refs[1].path == 'docs/guide.md')
        assert(refs[2].source == 'tool_argument' and refs[2].path == 'source/My Module')
        assert(refs[3].source == 'tool_output' and refs[3].path == 'output/report.txt')
        assert(refs[3].line == 3 and refs[3].start_byte == 20014)
    "#,
    )
    .unwrap();
    app.type_text("see output/rep");
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "see output/report.txt");
    app.run_lua_result("smelt.prompt.set_text('mail dev@')")
        .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(not smelt.signal.get('prompt_suggestion'))")
        .unwrap();
}

#[test]
fn autocomplete_reference_policy_is_configurable_and_preserves_root_paths() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.push_transcript_block(smelt_core::Block::Text {
        content: "See `Cargo.toml:8` and [guide](https://example.org/guide#intro)".into(),
    });
    app.run_lua_result(
        r#"
        _G.ac = require('smelt.plugins.autocomplete')
        ac.setup({ sources = { ac.references({
          sources = { 'assistant' }, kinds = { 'url', 'path' },
          include = function(ref) return ref.path or (ref.has_fragment and not ref.has_query) end,
        }) } })
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    for (prefix, result) in [
        ("open Cargo.", "open Cargo.toml"),
        ("see https://exa", "see https://example.org/guide#intro"),
    ] {
        app.run_lua_result("smelt.prompt.set_text('')").unwrap();
        app.type_text(prefix);
        app.drive_lua_tasks();
        app.press(KeyCode::Tab);
        assert_eq!(app.prompt_source(), result);
    }
    app.run_lua_result("smelt.prompt.set_text('open Cargo.')")
        .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result(
        "assert(smelt.signal.get('prompt_suggestion')); ac.setup({sources = {ac.history()}})",
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(not smelt.signal.get('prompt_suggestion'))")
        .unwrap();
}

#[test]
fn completer_extensions_merge_rank_and_remove_independently() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(80, 24);
    app.run_lua_result(
        r#"
        local extend = smelt.prompt.extend_completer
        local function provider(label)
          return extend('path', { candidates = function(before)
            if before == 'lib.' then
              calls = calls + 1
              return { prefix = 'lib.', items = { {label = label} } }
            end
          end })
        end
        _G.calls = 0
        _G.first = provider('lib.alpha')
        _G.second = provider('lib.beta')
        _G.duplicate = provider('lib.beta')
        _G.ranker = extend('path', { rank = function(rows, query)
          assert(query == 'lib.' and #rows <= 2)
          if #rows == 2 then rows[1], rows[2] = rows[2], rows[1] end
        end })
    "#,
    )
    .unwrap();
    app.type_text("open lib.");
    app.run_lua_result("calls = 0").unwrap();
    app.press(KeyCode::Tab);
    assert_eq!(app.eval_lua::<usize>("return calls"), Ok(3));
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_source(), "open lib.beta");
    app.run_lua_result("ranker:remove(); smelt.prompt.set_text('open lib.')")
        .unwrap();
    app.press(KeyCode::Tab);
    app.run_lua_result("first:remove()").unwrap();
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_source(), "open lib.beta");
    app.run_lua_result("second:remove(); smelt.prompt.set_text('open lib.')")
        .unwrap();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "open lib.beta");
}

#[test]
fn completer_extensions_rank_custom_rows_using_the_typed_query() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local register = smelt.prompt.register_completer
        local extend = smelt.prompt.extend_completer
        local rows = { { value = 'alpha' }, { value = 'beta' } }
        register({ name = 'custom', manual = true, auto = false,
          detect = function(text) if text == 'pick b' then return 5 end end,
          matches = function() return rows end,
          render = function(row) return row.value end,
          accept = function(row) smelt.prompt.set_text(row.value) end,
        })
        extend('custom', { rank = function(items, query)
          assert(query == 'b' and items ~= rows)
          items[1], items[2] = items[2], items[1]
        end })
    "#,
    )
    .unwrap();
    app.type_text("pick b");
    app.press(KeyCode::Tab);
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_source(), "beta");
}

#[test]
fn completer_item_key_keeps_selection_when_extensions_change() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local register = smelt.prompt.register_completer
        local extend = smelt.prompt.extend_completer
        register({ name = 'projects', manual = true, auto = false,
          detect = function(text) if text == 'proj' then return 0 end end,
          matches = function() return {{ value = 'one' }, { value = 'two' }} end,
          item_key = function(row) return row.value end,
          render = function(row) return row.value end,
          accept = function(row) smelt.prompt.set_text(row.value) end,
        })
        _G.ranker = extend('projects', { rank = function(rows)
          rows[1], rows[2] = rows[2], rows[1]
        end })
    "#,
    )
    .unwrap();
    app.type_text("proj");
    app.press(KeyCode::Tab);
    app.run_lua_result("ranker:remove()").unwrap();
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_source(), "two");
}

#[test]
fn inline_completion_notifies_once_when_provider_stops_suggesting() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(r#"
        _G.ended = {}
        smelt.prompt.register_inline_completer({ inline = function(text)
          if text == 'a' then return {text = 'apple', on_end = function(why) table.insert(ended, why) end} end
        end })
    "#).unwrap();
    app.type_text("a");
    app.drive_lua_tasks();
    app.type_text("b");
    app.drive_lua_tasks();
    app.run_lua_result("assert(table.concat(ended) == 'dismiss')")
        .unwrap();
}

#[test]
fn autocomplete_discards_late_replies_from_another_session() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        require('smelt.plugins.autocomplete')
        smelt.transcript.references = function()
          if waiting then return {} end
          smelt.task.external(function(id) _G.waiting = id end)
          return { { source = 'assistant', kind = 'path', path = 'old/project.rs' } }
        end
    "#,
    )
    .unwrap();
    app.fire_launch_ready();
    app.drive_lua_tasks_once();
    app.run_lua_result("assert(waiting)").unwrap();
    app.reset_session();
    app.run_lua_result("smelt.task.resume(waiting, true)")
        .unwrap();
    app.drive_lua_tasks();
    app.type_text("see old/pr");
    app.drive_lua_tasks();
    app.run_lua_result("assert(not smelt.signal.get('prompt_suggestion'))")
        .unwrap();
}

#[test]
fn autocomplete_ambiguous_references_use_the_manual_picker() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(80, 24);
    app.push_transcript_block(smelt_core::Block::Text {
        content: "See `libsrc/alpine.rs`.".into(),
    });
    app.run_lua_result("require('smelt.plugins.autocomplete')")
        .unwrap();
    app.publish_turn_end_for_probe();
    app.type_text("edit libsrc/al");
    app.drive_lua_tasks();
    app.run_lua_result("assert(smelt.signal.get('prompt_suggestion')); smelt.prompt.set_text('')")
        .unwrap();
    app.push_transcript_block(smelt_core::Block::Text {
        content: "Also `libsrc/alpha.rs`.".into(),
    });
    app.publish_turn_end_for_probe();
    app.type_text("edit libsrc/al");
    app.drive_lua_tasks();
    app.run_lua_result("assert(not smelt.signal.get('prompt_suggestion'))")
        .unwrap();
    app.press(KeyCode::Tab);
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("libsrc/alpha.rs") && frame.contains("libsrc/alpine.rs"),
        "{frame}"
    );
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_source(), "edit libsrc/alpha.rs");
}

#[test]
fn autocomplete_ranks_only_workspace_matches_and_forgets_them_on_reset() {
    let mut app = TestApp::builder()
        .with_vim(false)
        .with_ephemeral(true)
        .build();
    app.push_transcript_block(smelt_core::Block::Text {
        content: "See `lib/history.rs` and `missing/history.rs`.".into(),
    });
    app.run_lua_result(
        r#"
        require('smelt.plugins.autocomplete')
        smelt.files.search = function()
          return { items = {
            { label = 'bin/history.rs', path = 'bin/history.rs', kind = 'file' },
            { label = 'lib/history.rs', path = 'lib/history.rs', kind = 'file' },
          } }
        end
        smelt.files.accept = function() end
    "#,
    )
    .unwrap();
    app.publish_turn_end_for_probe();
    app.type_text("@his");
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "@lib/history.rs ");
    let before = app.session_id();
    app.reset_session();
    assert_ne!(app.session_id(), before, "reset failed: {:?}", app.toast());
    app.drive_lua_tasks();
    app.type_text("@his");
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "@bin/history.rs ");
}

#[test]
fn inline_completers_fall_through_and_respect_other_suggestions() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
        local register = smelt.prompt.register_inline_completer
        register({ inline = function(text, cursor)
          if text == 'a' then return { text = 'alpha' } end
        end })
        _G.second = register({ inline = function(text, cursor)
          if cursor == #text then return { text = text .. 'eta' } end
        end })
    "#
    ));
    app.type_text("a");
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "alpha");
    app.type_text(" b");
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "alpha beta");
    app.drive_lua_tasks();
    assert!(app.run_lua(
        r#"
        assert(smelt.signal.get('prompt_suggestion'))
        smelt.prompt.suggest({ text = 'external' })
        second:remove()
    "#
    ));
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "external");
}

#[test]
fn autocomplete_keeps_matching_edits_active_without_another_prediction() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 24);
    app.run_lua_result(
        r#"
        local ac = require('smelt.plugins.autocomplete')
        _G.reads = 0
        ac.setup({ sources = { ac.predict(function(text)
          reads = reads + 1
          if text == 'ca' then return { suffix = 'fé tests', confidence = 1 } end
        end) } })
        smelt.prompt.set_text('ca')
        "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    for key in [
        KeyCode::Char('f'),
        KeyCode::Char('é'),
        KeyCode::Backspace,
        KeyCode::Char('é'),
        KeyCode::Char(' '),
        KeyCode::Char('t'),
        KeyCode::Char('e'),
        KeyCode::Char('s'),
    ] {
        app.press(key);
        app.drive_lua_tasks();
        assert!(app.render_to_frame().text().contains("café tests"));
        app.run_lua_result("assert(reads == 1 and smelt.signal.get('prompt_suggestion'))")
            .unwrap();
    }
    app.run_lua_result("assert(not smelt.prompt.accept_suggestion(true))")
        .unwrap();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "café tests");
}

#[test]
fn inline_completion_previews_backspace_while_rechecking_the_shorter_prefix() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 24);
    app.run_lua_result(
        r#"
        smelt.prompt.register_inline_completer({ inline = function(text)
          if text == 'café' then return { text = 'café tests' } end
          smelt.task.external(function(id) _G.waiting = id end)
        end })
        smelt.prompt.set_text('café')
        "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.press(KeyCode::Backspace);
    app.drive_lua_tasks();
    assert_eq!(app.prompt_source(), "caf");
    assert!(app.render_to_frame().text().contains("café tests"));
    app.run_lua_result(
        "assert(not smelt.prompt.accept_suggestion()); smelt.task.resume(waiting, true)",
    )
    .unwrap();
    app.drive_lua_tasks();
    assert!(!app.render_to_frame().text().contains("café tests"));
}

#[test]
fn inline_completion_keeps_typed_through_preview_until_provider_replies() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 24);
    assert!(app.run_lua(
        r#"
        smelt.prompt.register_inline_completer({ inline = function(text)
          if text == 'a' then return { text = 'alphabet' } end
          smelt.task.external(function(id) _G.waiting = id end)
        end })
    "#
    ));
    app.type_text("a");
    app.drive_lua_tasks();
    assert!(app.render_to_frame().text().contains("alphabet"));
    app.type_text("l");
    app.drive_lua_tasks_once();
    assert!(app.run_lua("assert(waiting and not smelt.prompt.accept_suggestion())"));
    assert!(app.render_to_frame().text().contains("alphabet"));
    assert!(app.run_lua("smelt.task.resume(waiting, true)"));
    app.drive_lua_tasks();
    assert!(!app.render_to_frame().text().contains("alphabet"));
}

#[test]
fn removing_an_inline_provider_preserves_other_pending_providers() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
        local register = smelt.prompt.register_inline_completer
        _G.first = register({ inline = function() end })
        register({ inline = function()
          smelt.task.external(function(id) _G.waiting = id end)
        end })
        _G.skip = register({ inline = function() return { text = 'wrong' } end })
        register({ inline = function() return { text = 'alpha' } end })
    "#
    ));
    app.type_text("a");
    app.drive_lua_tasks_once();
    assert!(app.run_lua("first:remove(); skip:remove(); smelt.task.resume(waiting, true)"));
    app.drive_lua_tasks();
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "alpha");
}

#[test]
fn dismissing_pending_inline_completion_prevents_late_preview() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
        smelt.prompt.register_inline_completer({ inline = function(text)
          smelt.task.external(function(id) _G.waiting = id end)
          return { text = text .. 'late' }
        end })
    "#
    ));
    app.type_text("a");
    app.drive_lua_tasks_once();
    assert!(app.run_lua("assert(waiting)"));
    app.press(KeyCode::Esc);
    assert!(app.run_lua("smelt.task.resume(waiting, true)"));
    app.drive_lua_tasks();
    assert!(app.run_lua("assert(not smelt.signal.get('prompt_suggestion'))"));
}

#[test]
fn lua_history_matches_default_to_a_page_but_search_lists_all_indices() {
    let mut app = TestApp::builder().build();
    for i in 0..60 {
        app.push_history_entry(format!("page test {i}"));
    }
    assert!(app.run_lua(
        r#"
        local h = smelt.prompt.history
        assert(#h.matches("") == 50 and #h.matches("page test", {}) == 50)
        assert(#h.matches("page test", {limit = 55}) == 55)
        assert(#h.search("page test") == 60)
    "#
    ));
}

#[test]
fn lua_history_matches_keep_latest_original_prompt_and_stored_frequency() {
    let mut app = TestApp::builder().build();
    for entry in [
        "run the tests",
        "run the benchmark",
        "  run the tests\n",
        "  run the tests\n",
    ] {
        app.push_history_entry(entry.into());
    }
    assert!(app.run_lua(
        r#"
        local h = smelt.prompt.history
        local rows = h.matches("run the", { limit = 1 })
        assert(#rows == 1)
        local row = rows[1]
        assert(row.text == "  run the tests\n" and row.frequency == 2)
        assert(row.index == #h.entries() and row.match == "prefix")
        assert(h.entry(row.index) == row.text and h.entry(row.index + 1) == nil)
        assert(h.entry(0) == nil and #h.matches("run", {limit = 0}) == 0)
        for query, kind in pairs({[""] = "recent", ["run the tests"] = "exact",
                tests = "word_start", ests = "substring", tsts = "fuzzy"}) do
            local indices = h.search(query)
            local matches = h.matches(query)
            assert(#indices == #matches and matches[1].match == kind)
            for i, item in ipairs(matches) do
                assert(item.index == indices[i] and item.text == h.entry(item.index))
            end
        end
    "#
    ));
}

fn undo(app: &mut TestApp) -> String {
    app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
    app.state().prompt_text
}

#[test]
fn typing_undoes_one_word_at_a_time() {
    let mut app = TestApp::builder().build();
    app.type_text("hello world");
    assert_eq!(undo(&mut app), "hello ");
    assert_eq!(undo(&mut app), "");
}

#[test]
fn a_burst_of_backspaces_undoes_in_one_step() {
    let mut app = TestApp::builder().build();
    app.type_text("hello");
    app.press(KeyCode::Backspace);
    app.press(KeyCode::Backspace);
    assert_eq!(undo(&mut app), "hello");
    assert_eq!(undo(&mut app), "");
}

#[test]
fn moving_the_cursor_ends_the_typing_undo_step() {
    let mut app = TestApp::builder().build();
    app.type_text("ac");
    app.press(KeyCode::Left);
    app.type_text("b");
    assert_eq!(undo(&mut app), "ac");
}

#[test]
fn undo_skips_deletes_that_removed_nothing() {
    let mut app = TestApp::builder().build();
    app.type_text("hello");
    app.press_mod(KeyCode::Backspace, KeyModifiers::SUPER);
    app.press_mod(KeyCode::Backspace, KeyModifiers::SUPER);
    assert_eq!(undo(&mut app), "hello");
}

#[test]
fn prompt_marks_show_text_that_wraps_with_the_prompt_and_stays_out_of_it() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 24);
    app.type_text("rename getOrder to");
    assert!(app.run_lua(
        r#"
        local ns = smelt.ns("test.ghost")
        local text = smelt.prompt.text()
        smelt.prompt.mark(ns, #text, { virt_text = " fetchOrder in order.go and in every caller" })
        smelt.prompt.mark(ns, 7, { ["end"] = 15, style = { crossedout = true } })
        _G.ghost_ns = ns
        "#
    ));
    let frame = app.render_to_frame();
    let rows: Vec<&str> = frame.rows.iter().map(String::as_str).collect();
    let first = rows
        .iter()
        .position(|row| row.contains("rename getOrder to fetchOrder"))
        .unwrap_or_else(|| panic!("ghost text missing:\n{}", frame.text()));
    assert!(
        rows[first + 1].contains("every caller"),
        "the ghost text wraps onto the next row:\n{}",
        frame.text()
    );
    let struck = rows[first].find("getOrder").unwrap() as u16;
    assert!(frame.style_at(struck, first as u16).unwrap().crossedout);
    assert!(!frame.style_at(struck - 2, first as u16).unwrap().crossedout);
    assert_eq!(app.prompt_source(), "rename getOrder to");

    app.type_text(" f");
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("rename getOrder to f fetchOrder"),
        "typed text goes before the ghost text:\n{frame}"
    );

    assert!(app.run_lua("smelt.prompt.clear_ns(_G.ghost_ns)"));
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("fetchOrder"), "{frame}");
}

#[test]
fn prompt_suggestion_draws_as_a_diff_and_tab_applies_it() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 24);
    app.type_text("pleas updaet");
    assert!(app.run_lua(
        r#"
        smelt.prompt.suggest({
          text = "please update",
          on_end = function(reason) _G.ended = reason end,
        })
        "#
    ));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("please updaette"), "{frame}");
    assert_eq!(app.prompt_source(), "pleas updaet");

    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "please update");
    assert_eq!(
        app.eval_lua::<String>("return _G.ended"),
        Ok("accept".into())
    );
    assert_eq!(app.eval_lua::<i64>("return smelt.prompt.cursor()"), Ok(13));
    assert!(!app.render_to_frame().text().contains("updaette"));
}

#[test]
fn prompt_suggestion_cut_inside_a_word_draws_as_whole_words() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 24);
    app.type_text("rename to");
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "rename to go" })"#));
    let (x, y) = app
        .screen_position("rename to go")
        .expect("suggestion drawn");
    let frame = app.render_to_frame();
    let dim = |col: u16| frame.style_at(x + col, y).unwrap().dim;
    assert!(!dim(8), "the typed \"to\" keeps its style");
    assert!(dim(10) && dim(11), "\"go\" is ghost text");
}

fn prompt_caret(app: &TestApp) -> (u16, u16) {
    let rect = app.tui.ui.split_rect(crate::app::PROMPT_WIN).unwrap();
    app.tui
        .prompt_win()
        .caret_position(app.tui.prompt_buf(), rect.width, rect.height)
        .unwrap()
}

#[test]
fn prompt_suggestion_keeps_the_cursor_before_ghost_text_on_a_blank_line() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(r#"smelt.prompt.set_text("todo:\n")"#));
    app.render_to_frame();
    let (row, col) = prompt_caret(&app);
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "todo:\nadd tests" })"#));
    assert!(app.render_to_frame().text().contains("add tests"));
    assert_eq!(prompt_caret(&app), (row, col));
    app.type_text("a");
    assert_eq!(app.prompt_source(), "todo:\na");
    assert!(app.render_to_frame().text().contains("add tests"));
    assert_eq!(prompt_caret(&app), (row, col + 1));
}

#[test]
fn prompt_suggestion_keeps_typed_letters_before_a_late_preview() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 24);
    let preview = r#"smelt.prompt.suggest({ text = "can you add a test" })"#;
    app.type_text("can you ");
    assert!(app.run_lua(preview));
    app.type_text("a");
    app.render_to_frame();
    let cursor = prompt_caret(&app);

    // A fresh reply for "can you a" must not match the typed 'a' to the later word.
    assert!(app.run_lua(preview));
    let (x, y) = app.screen_position("can you add a test").unwrap();
    let frame = app.render_to_frame();
    assert_eq!(prompt_caret(&app), cursor);
    assert!(!frame.style_at(x + 8, y).unwrap().dim, "typed 'a'");
    assert!(frame.style_at(x + 12, y).unwrap().dim, "suggested 'a'");
    app.type_text("d");
    assert_eq!(app.prompt_source(), "can you ad");
    assert!(app.render_to_frame().text().contains("can you add a test"));
}

#[test]
fn prompt_suggestion_keeps_typing_aligned_while_correcting_an_earlier_word() {
    let mut app = TestApp::builder().build();
    app.type_text("plese can you ");
    let preview = r#"smelt.prompt.suggest({ text = "please can you add a test" })"#;
    assert!(app.run_lua(preview));
    app.type_text("a");
    app.render_to_frame();
    let cursor = prompt_caret(&app);
    assert!(app.run_lua(preview));
    app.render_to_frame();
    assert_eq!(prompt_caret(&app), cursor);

    app.type_text("dd a");
    assert_eq!(app.prompt_source(), "plese can you add a");
    assert!(app
        .render_to_frame()
        .text()
        .contains("please can you add a test"));
    assert!(app.run_lua(preview));
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "please can you add a test");
}

#[test]
fn prompt_suggestion_anchors_before_an_existing_suffix() {
    let mut app = TestApp::builder().build();
    app.type_text("can you a test");
    assert!(app.run_lua(
        r#"
        smelt.prompt.set_cursor(#"can you a")
        smelt.prompt.suggest({ text = "can you add a test" })
        "#
    ));
    app.type_text("d");
    assert_eq!(app.prompt_source(), "can you ad test");
    assert!(app.render_to_frame().text().contains("can you add a test"));
}

#[test]
fn typing_into_ghost_text_keeps_the_rest_still_before_the_provider_replies() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 24);
    app.type_text("run");
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "run café tests" })"#));
    let position = app.screen_position("tests").expect("ghost suffix");
    for typed in [" ", "c", "af", "é"] {
        app.type_text(typed);
        assert_eq!(app.screen_position("tests"), Some(position));
        assert!(app.render_to_frame().text().contains("run café tests"));
    }
    assert_eq!(app.prompt_source(), "run café");
    assert_eq!(
        app.eval_lua::<bool>("return smelt.prompt.accept_suggestion()"),
        Ok(false)
    );
    app.press(KeyCode::Backspace);
    assert_eq!(app.screen_position("tests"), Some(position));
    app.type_text("x");
    assert!(app.screen_position("tests").is_none());
}

#[test]
fn resetting_the_session_dismisses_a_suggestion_even_when_the_prompt_stays_empty() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"smelt.prompt.suggest({ text = "old", on_end = function(reason) ended = reason end })"#,
    ));
    app.reset_session();
    app.tick_signals();
    assert_eq!(app.eval_lua::<String>("return ended"), Ok("dismiss".into()));
    assert_eq!(
        app.eval_lua::<bool>("return smelt.prompt.accept_suggestion()"),
        Ok(false)
    );
}

#[test]
fn prompt_suggestion_stops_accepting_once_the_prompt_changes() {
    let mut app = TestApp::builder().build();
    app.type_text("abc");
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "abcdef" })"#));
    app.type_text("x");
    assert_eq!(
        app.eval_lua::<bool>("return smelt.prompt.accept_suggestion()"),
        Ok(false)
    );
    assert_eq!(app.prompt_source(), "abcx");
    assert_eq!(
        app.eval_lua::<bool>("return smelt.prompt.dismiss_suggestion()"),
        Ok(true)
    );
}

#[test]
fn prompt_suggestion_stops_accepting_and_gives_tab_back_once_the_cursor_moves() {
    let mut app = TestApp::builder().build();
    app.type_text("abc");
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "abcdef" })"#));
    app.press(KeyCode::Left);
    app.render_to_frame();
    app.tick_signals();
    assert_eq!(
        app.eval_lua::<bool>("return smelt.signal.get('prompt_suggestion')"),
        Ok(false)
    );
    assert_eq!(
        app.eval_lua::<bool>("return smelt.prompt.accept_suggestion()"),
        Ok(false)
    );
    assert_eq!(app.prompt_source(), "abc");
}

#[test]
fn accepting_a_prompt_suggestion_keeps_an_attachment_it_draws_unchanged() {
    let mut app = TestApp::builder().build();
    app.type_text("foo ");
    app.insert_attachment("screenshot.png".into());
    app.type_text(" bar");
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "Foo  Bar" })"#));
    app.press(KeyCode::Tab);
    assert_eq!(
        app.eval_lua::<String>("return smelt.prompt.text()"),
        Ok("Foo  Bar".into())
    );
    let marker = smelt_buffer::ATTACHMENT_MARKER;
    assert_eq!(app.prompt_source(), format!("Foo {marker} Bar"));
}

#[test]
fn prompt_suggestion_keeps_attachments_inside_replaced_text_and_undo_restores_positions() {
    let mut app = TestApp::builder().build();
    app.type_text("ab");
    app.insert_attachment("first.png".into());
    app.type_text("cd");
    app.insert_attachment("second.png".into());
    app.type_text("ef");
    let before = app.prompt_source();
    assert!(app.run_lua(r#"smelt.prompt.suggest({ text = "xyz" })"#));
    app.press(KeyCode::Tab);
    let marker = smelt_buffer::ATTACHMENT_MARKER;
    assert_eq!(app.prompt_source(), format!("{marker}{marker}xyz"));
    undo(&mut app);
    assert_eq!(app.prompt_source(), before);
}

#[test]
fn prompt_suggestion_accepts_only_an_explicit_partial_target() {
    let mut app = TestApp::builder().build();
    app.type_text("go");
    assert!(app.run_lua(
        r#"
        smelt.prompt.suggest({ text = "go home" })
        assert(not smelt.prompt.accept_suggestion(true))
        smelt.prompt.suggest({
          text = "go home now",
          partial = { text = "go home", cursor = 3 },
          on_end = function(reason) _G.ended = reason end,
        })
    "#
    ));
    app.press_mod(KeyCode::Right, KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), "go home");
    assert_eq!(app.eval_lua::<i64>("return smelt.prompt.cursor()"), Ok(3));
    assert_eq!(
        app.eval_lua::<String>("return _G.ended"),
        Ok("partial".into())
    );
}

#[test]
fn invalid_prompt_suggestion_keeps_the_one_shown() {
    let mut app = TestApp::builder().build();
    app.type_text("abc");
    assert!(app.run_lua(
        r#"
        smelt.prompt.suggest({
          text = "abcdef",
          on_end = function(reason) _G.ended = reason end,
        })
        _G.ok = pcall(smelt.prompt.suggest, { text = "other", partial = {} })
        "#
    ));
    assert_eq!(app.eval_lua::<bool>("return _G.ok"), Ok(false));
    assert_eq!(app.eval_lua::<bool>("return _G.ended == nil"), Ok(true));
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "abcdef");
}

#[test]
fn prompt_replace_ranges_applies_every_change_against_the_text_before() {
    let mut app = TestApp::builder().build();
    app.type_text("foo bar baz");
    assert_eq!(
        app.eval_lua::<i64>(
            r#"return smelt.prompt.replace_ranges({
              { start = 8, ["end"] = 11, text = "QUX" },
              { start = 0, ["end"] = 3, text = "x" },
            })"#
        ),
        Ok(9)
    );
    assert_eq!(app.prompt_source(), "x bar QUX");
}

#[test]
fn esc_out_of_vim_insert_mode_dismisses_the_prompt_suggestion() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("abc");
    assert!(app.run_lua(
        r#"smelt.prompt.suggest({
          text = "abcdef",
          on_end = function(reason) _G.ended = reason end,
        })"#
    ));
    app.press(KeyCode::Esc);
    app.tick_signals();
    assert_eq!(app.state().vim_mode, VimMode::Normal);
    assert_eq!(
        app.eval_lua::<String>("return _G.ended"),
        Ok("dismiss".into())
    );
}

#[test]
fn a_replaced_prompt_suggestion_tells_its_suggester() {
    let mut app = TestApp::builder().build();
    app.type_text("abc");
    assert!(app.run_lua(
        r#"
        _G.ends = {}
        local function suggest(name, text)
          smelt.prompt.suggest({
            text = smelt.prompt.text() .. text,
            on_end = function(reason) table.insert(_G.ends, name .. ":" .. reason) end,
          })
        end
        suggest("first", "def")
        suggest("second", "xyz")
        "#
    ));
    app.press(KeyCode::Esc);
    assert_eq!(
        app.eval_lua::<String>("return table.concat(_G.ends, ' ')"),
        Ok("first:replaced second:dismiss".into())
    );
}

#[test]
fn prompt_suggestion_takes_tab_before_path_completion() {
    let mut app = TestApp::builder().build();
    app.type_text("look at src/");
    assert!(app.run_lua(
        r#"
        local text = smelt.prompt.text()
        smelt.prompt.suggest({ text = text .. "main.rs" })
        "#
    ));
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "look at src/main.rs");
}

#[test]
fn a_binding_that_passes_falls_back_to_the_default_it_overrides() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"smelt.keymap.set("i", "<CR>", function() _G.seen = true; return false end, { scope = "prompt" })"#
    ));
    app.type_text("hi");
    app.press(KeyCode::Enter);
    assert_eq!(app.eval_lua::<bool>("return _G.seen"), Ok(true));
    assert_eq!(app.prompt_source(), "", "the prompt's submit still ran");
}
