use super::*;
use protocol::TurnEvent;

fn user_blocks(app: &mut TestApp) -> Vec<(String, Vec<String>)> {
    let ids = app
        .conversation_probe()
        .transcript()
        .history()
        .window()
        .to_vec();
    let inspect = |history: &smelt_transcript::transcript_model::BlockHistory| {
        history
            .window()
            .iter()
            .filter_map(|id| history.block(*id))
            .filter_map(|block| match block {
                smelt_transcript::transcript_model::Block::User {
                    text, image_labels, ..
                } => Some((
                    text.clone(),
                    image_labels
                        .iter()
                        .map(|label| text[label.range.clone()].to_owned())
                        .collect(),
                )),
                _ => None,
            })
            .collect()
    };
    if let Some(blocks) = app.with_resident_transcript_blocks(&ids, inspect) {
        return blocks;
    }
    app.render_silent();
    app.with_resident_transcript_blocks(&ids, inspect)
        .expect("test inspection should load canonical transcript blocks")
}

fn insert_image(app: &mut TestApp, label: &str, data_url: &str) {
    app.insert_image_attachment(label.to_string(), data_url.to_string());
}

#[test]
fn vim_insert_double_esc_is_quiet_without_rewindable_turns() {
    let mut app = TestApp::builder().with_vim(true).build();

    app.press(KeyCode::Esc);
    assert_eq!(app.state().vim_mode, VimMode::Normal);

    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);

    let state = app.state();
    assert!(state.active_modal.is_none());
    assert!(
        state.notification.is_none(),
        "Esc-Esc should do nothing when there are no turns to rewind"
    );
}

#[test]
fn vim_insert_double_esc_opens_rewind_dialog_when_idle() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.push_user_block("write the parser");
    assert_eq!(app.state().vim_mode, VimMode::Insert);

    app.press(KeyCode::Esc);
    let after_first = app.state();
    assert_eq!(after_first.vim_mode, VimMode::Normal);
    assert!(
        after_first.active_modal.is_none(),
        "first Esc is only the local Vim action"
    );

    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);

    assert!(
        app.state().active_modal.is_some(),
        "second Esc should complete the idle Esc-Esc rewind chord"
    );
}

#[test]
fn double_esc_can_rewind_after_cancelling_quota_pause() {
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.start_submitted_turn("retry this request");
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "quota exceeded".into(),
                kind: Some(protocol::ModelErrorKind::Quota),
                retry_at_ms: Some(123_000),
            },
        )));

        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);
        app.wait_for_turn_dispatch();
        drive_lua_tasks(&mut app);
        assert!(
            app.state().active_modal.is_none(),
            "first Esc-Esc cancels quota recovery"
        );
        assert!(app
            .eval_lua::<bool>(
                r#"
                local state = smelt.engine.state()
                return state.paused and state.error_kind == "quota" and state.continuation_token == nil
            "#,
            )
            .unwrap());

        app.press(KeyCode::Esc);
        app.press(KeyCode::Esc);
        app.wait_for_lua_dialog();

        assert!(
            app.state().active_modal.is_some(),
            "Esc-Esc should open rewind after quota recovery was cancelled (vim={vim})"
        );
    }
}

#[test]
fn escape_unqueues_before_rewinding_idle_session() {
    for vim in [false, true] {
        for double in [false, true] {
            let mut app = TestApp::builder().with_vim(vim).build();
            app.push_user_block("previous turn");
            app.push_queued_message("follow-up".into());
            if !double {
                assert!(app.run_lua("smelt.keymap.unset('', '<Esc><Esc>')"));
                if vim {
                    assert!(app.run_lua("smelt.vim.set_mode('normal')"));
                }
            }

            app.press(KeyCode::Esc);
            if double {
                app.press(KeyCode::Esc);
            }
            drive_lua_tasks(&mut app);

            let state = app.state();
            assert!(state.queued_inputs.is_empty());
            assert_eq!(state.prompt_text, "follow-up");
            assert!(state.active_modal.is_none());
        }
    }
}

#[test]
fn escape_unqueues_before_cancelling_or_rewinding_quota_pause() {
    for vim in [false, true] {
        for cancelled in [false, true] {
            for double in [false, true] {
                let mut app = TestApp::builder().with_vim(vim).build();
                app.start_submitted_turn("retry this request");
                app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                    TurnEvent::TurnError {
                        message: "quota exceeded".into(),
                        kind: Some(protocol::ModelErrorKind::Quota),
                        retry_at_ms: Some(123_000),
                    },
                )));
                app.wait_for_turn_dispatch();
                if cancelled {
                    assert!(app.run_lua("smelt.engine.cancel()"));
                }
                let token = app
                    .eval_lua::<Option<u64>>("return smelt.engine.state().continuation_token")
                    .unwrap();

                app.type_text("steering");
                app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
                app.type_text("follow-up");
                app.press(KeyCode::Enter);
                assert_eq!(app.state().queued_inputs, vec!["steering", "follow-up"]);
                app.type_text("draft");

                if !double {
                    assert!(app.run_lua("smelt.keymap.unset('', '<Esc><Esc>')"));
                    if vim {
                        assert!(app.run_lua("smelt.vim.set_mode('normal')"));
                    }
                }
                app.press(KeyCode::Esc);
                if double {
                    app.press(KeyCode::Esc);
                }
                drive_lua_tasks(&mut app);

                let state = app.state();
                assert!(state.queued_inputs.is_empty());
                assert_eq!(state.prompt_text, "steering\nfollow-up\ndraft");
                assert!(state.active_modal.is_none());
                assert!(!state.agent_running);
                if vim {
                    assert_eq!(
                        state.vim_mode,
                        if double {
                            VimMode::Insert
                        } else {
                            VimMode::Normal
                        }
                    );
                }
                assert_eq!(
                    app.eval_lua::<Option<u64>>("return smelt.engine.state().continuation_token")
                        .unwrap(),
                    token
                );
            }
        }
    }
}

#[test]
fn vim_insert_double_esc_cancels_running_agent_on_second_press() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_turn(1);
    assert_eq!(app.state().vim_mode, VimMode::Insert);
    assert!(app.agent_running());

    app.press(KeyCode::Esc);
    assert!(app.agent_running(), "first Esc is the local Vim action");
    assert_eq!(app.state().vim_mode, VimMode::Normal);

    app.press(KeyCode::Esc);
    assert!(!app.agent_running(), "second Esc cancels the agent");
}

#[test]
fn vim_insert_double_esc_rewinds_active_user_turn_before_output() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_submitted_turn("wrong prompt");

    app.press(KeyCode::Esc);
    assert!(app.agent_running(), "first Esc is the local Vim action");
    assert_eq!(app.state().vim_mode, VimMode::Normal);

    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    app.render_silent();
    let after_second = app.state();
    assert!(
        !after_second.agent_running,
        "second Esc rewinds the active turn"
    );
    assert_eq!(after_second.prompt_text, "wrong prompt");
    assert!(user_blocks(&mut app).is_empty());
}

#[test]
fn vim_insert_double_esc_rewinds_active_command_by_history_index() {
    let mut app = TestApp::builder().with_vim(true).build();
    let context = protocol::HistoryItem::note(protocol::HistoryNote::context(
        "Current working directory: /workspace.",
    ));
    app.tui.conversation.append_history_item(context.clone());
    assert!(app.start_command_request_turn(
        "/review".into(),
        "expanded review prompt".into(),
        crate::app::custom_commands::CommandOverrides::default(),
        crate::app::CommandTurnStart::Fresh,
    ));

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    app.render_silent();

    let after_second = app.state();
    assert!(!after_second.agent_running);
    assert_eq!(after_second.prompt_text, "/review");
    let history = app.model_history();
    assert_eq!(history.first(), Some(&context));
    assert!(history
        .iter()
        .all(|item| matches!(item, protocol::HistoryItem::Note(_))));
    assert!(user_blocks(&mut app).is_empty());
}

#[test]
fn empty_reasoning_does_not_count_as_assistant_output() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_submitted_turn("wrong prompt");
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::ReasoningPartFinished {
            id: "summary".into(),
            kind: protocol::ReasoningKind::Summary,
            title: Some("  ".into()),
            content: "\n\t".into(),
        },
    )));

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    app.render_silent();

    let after_second = app.state();
    assert!(!after_second.agent_running);
    assert_eq!(after_second.prompt_text, "wrong prompt");
    assert!(user_blocks(&mut app).is_empty());
}

#[test]
fn vim_insert_double_esc_only_cancels_after_assistant_output() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_submitted_turn("keep prompt");
    app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
        delta: "started".into(),
    }));

    app.press(KeyCode::Esc);
    assert!(app.agent_running(), "first Esc is the local Vim action");
    assert_eq!(app.state().vim_mode, VimMode::Normal);

    app.press(KeyCode::Esc);
    let after_second = app.state();
    assert!(!after_second.agent_running, "second Esc cancels the agent");
    assert_eq!(after_second.prompt_text, "");
    assert_eq!(
        user_blocks(&mut app),
        vec![("keep prompt".to_string(), vec![])]
    );
}

#[test]
fn vim_insert_double_esc_unqueues_messages_on_second_press() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_turn(1);
    app.push_queued_message("queued".to_string());

    app.press(KeyCode::Esc);
    let after_first = app.state();
    assert!(after_first.agent_running);
    assert_eq!(after_first.vim_mode, VimMode::Normal);
    assert_eq!(after_first.queued_inputs, vec!["queued".to_string()]);
    assert_eq!(after_first.prompt_text, "");

    app.press(KeyCode::Esc);
    let after_second = app.state();
    assert!(
        after_second.agent_running,
        "unqueue does not cancel the turn"
    );
    assert!(after_second.queued_inputs.is_empty());
    assert_eq!(after_second.prompt_text, "queued");
}

#[test]
fn vim_yank_in_overlay_viewer_writes_system_clipboard() {
    let mut app = TestApp::builder().with_vim(true).build();
    let leaf = app.open_readonly_overlay_fixture(vec!["alpha beta".into(), "gamma".into()], None);
    app.render_silent();

    app.type_char('v');
    app.type_char('e');
    app.type_char('y');

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "alpha"
    );
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some("alpha")
    );
    assert_eq!(
        app.ui_probe().win(leaf).expect("overlay window").vim_mode(),
        VimMode::Normal
    );
    assert!(
        app.ui_probe()
            .win(leaf)
            .expect("overlay window")
            .byte_yank_flash_until()
            .is_some(),
        "byte-backed overlay yank should record a source-local flash"
    );

    // The block cursor paints over the last yanked cell.
    assert_eq!(
        app.highlighted_text("YankFlash"),
        vec!["alph"],
        "yanked overlay selection should flash in the focused dialog viewer"
    );

    app.clock.advance(
        smelt_buffer::kill_ring::YANK_FLASH_DURATION + std::time::Duration::from_millis(1),
    );
    assert!(
        app.highlighted_text("YankFlash").is_empty(),
        "expired overlay yank flash should clear like transcript flashes"
    );
}

#[test]
fn keyboard_yank_in_readonly_viewer_preserves_grapheme_clusters() {
    let mut app = TestApp::builder().with_vim(true).build();
    let expected = "besta\u{308}tigt 日本 👩\u{200d}💻 9\u{fe0f} 🇨🇦";
    app.open_readonly_overlay_fixture(vec![expected.into()], None);
    app.render_silent();

    app.type_char('v');
    app.type_char('$');
    app.type_char('y');

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        expected
    );
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some(expected)
    );
}

#[test]
fn vim_terminal_paste_exits_visual_mode() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("abc");
    app.press(KeyCode::Esc);
    app.type_char('v');
    assert_eq!(app.state().vim_mode, VimMode::Visual);

    app.feed_one(SourceEvent::Term(Event::Paste("X".into())));

    assert_eq!(app.state().prompt_text, "abX");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn vim_terminal_paste_exits_visual_line_mode() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("one\ntwo\nthree");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT);
    assert_eq!(app.state().vim_mode, VimMode::VisualLine);

    app.feed_one(SourceEvent::Term(Event::Paste("THREE".into())));

    assert_eq!(app.state().prompt_text, "one\ntwo\nTHREE");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn ctrl_r_searches_history_outside_vim_normal_mode() {
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.push_history_entry("current draft from history".into());
        app.type_text("current draft");
        app.render_silent();
        app.press_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.feed_one(SourceEvent::LuaWakeup);
        let frame = app.render_to_frame();
        assert!(
            frame.text().contains("current draft from history"),
            "vim={vim}, frame:\n{}",
            frame.text()
        );
        app.press(KeyCode::Esc);
        app.feed_one(SourceEvent::LuaWakeup);
        assert_eq!(app.state().prompt_text, "current draft");
        assert!(!app
            .render_to_frame()
            .text()
            .contains("current draft from history"));
        app.assert_invariants();
    }
}

#[test]
fn vim_visual_enter_submits_selection_only() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("alpha beta gamma");
    app.press(KeyCode::Esc);
    app.type_char('0');
    app.type_char('w');
    app.type_char('v');
    app.type_char('e');

    app.press(KeyCode::Enter);

    let blocks = user_blocks(&mut app);
    assert_eq!(blocks, vec![("beta".to_string(), vec![])]);
    assert_eq!(app.state().prompt_text, "alpha  gamma");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn vim_visual_line_enter_submits_selected_lines_only() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("one\ntwo\nthree");
    app.press(KeyCode::Esc);
    app.type_char('k');
    app.type_char('0');
    app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT);

    app.press(KeyCode::Enter);

    let blocks = user_blocks(&mut app);
    assert_eq!(blocks, vec![("two".to_string(), vec![])]);
    assert_eq!(app.state().prompt_text, "one\nthree");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn vim_visual_line_enter_carries_only_selected_attachments() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("keep ");
    insert_image(&mut app, "keep.png", "data:image/png;base64,KEEP");
    app.type_text("\nsend ");
    insert_image(&mut app, "send.png", "data:image/png;base64,SEND");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT);

    app.press(KeyCode::Enter);

    let blocks = user_blocks(&mut app);
    assert_eq!(
        blocks,
        vec![(
            "send [send.png]".to_string(),
            vec!["[send.png]".to_string()]
        )]
    );
    assert_eq!(
        app.state().prompt_text,
        format!("keep {}", crate::input::ATTACHMENT_MARKER)
    );
    assert_eq!(app.prompt_attachment_count(), 1);
}

#[test]
fn vim_visual_ctrl_q_steers_selection_only() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_turn(1);
    app.drain_engine_sends();
    app.type_text("alpha beta gamma");
    app.press(KeyCode::Esc);
    app.type_char('0');
    app.type_char('w');
    app.type_char('v');
    app.type_char('e');
    app.clear_actions();

    app.press_mod(KeyCode::Char('q'), KeyModifiers::CONTROL);

    assert_eq!(app.queued_request_count(), 1);
    assert_eq!(app.state().prompt_text, "alpha  gamma");
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                    if input.provider_content().text_content() == "beta")
    )));
}

#[test]
fn vim_visual_ctrl_q_with_image_steers_and_restores_selection() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_turn(1);
    app.drain_engine_sends();
    app.type_text("keep ");
    insert_image(&mut app, "keep.png", "data:image/png;base64,KEEP");
    app.type_text("\nsend ");
    insert_image(&mut app, "send.png", "data:image/png;base64,SEND");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT);
    app.clear_actions();

    app.press_mod(KeyCode::Char('q'), KeyModifiers::CONTROL);

    assert_eq!(app.queued_request_count(), 1);
    assert_eq!(
        app.state().prompt_text,
        format!("keep {}", crate::input::ATTACHMENT_MARKER)
    );
    assert_eq!(app.prompt_attachment_count(), 1);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
            if input.provider_content().image_count() == 1)
    )));

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.answer_withdraw();
    assert_eq!(app.queued_request_count(), 0);
    assert_eq!(
        app.state().prompt_text,
        format!("send {0}\nkeep {0}", crate::input::ATTACHMENT_MARKER)
    );
    assert_eq!(app.prompt_attachment_count(), 2);
}

#[test]
fn vim_visual_ctrl_s_stashes_selection_only() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("alpha beta gamma");
    app.press(KeyCode::Esc);
    app.type_char('0');
    app.type_char('w');
    app.type_char('v');
    app.type_char('e');

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);

    assert_eq!(app.state().prompt_text, "alpha  gamma");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("◌ stashed"), "{frame}");

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);

    assert_eq!(app.state().prompt_text, "beta\nalpha  gamma");
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("◌ stashed"), "{frame}");
}

#[test]
fn vim_visual_line_ctrl_s_stashes_selected_lines_with_their_attachments() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("keep ");
    insert_image(&mut app, "keep.png", "data:image/png;base64,KEEP");
    app.type_text("\nstash ");
    insert_image(&mut app, "stash.png", "data:image/png;base64,STASH");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT);

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);

    let marker = crate::input::ATTACHMENT_MARKER;
    assert_eq!(app.state().prompt_text, format!("keep {marker}"));
    assert_eq!(app.prompt_attachment_count(), 1);

    app.press(KeyCode::Char('d'));
    app.press(KeyCode::Char('d'));
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);

    assert_eq!(app.state().prompt_text, format!("stash {marker}"));
    assert_eq!(app.prompt_attachment_count(), 1);
    app.press(KeyCode::Enter);
    assert_eq!(
        user_blocks(&mut app),
        vec![(
            "stash [stash.png]".to_string(),
            vec!["[stash.png]".to_string()]
        )]
    );
}

#[test]
fn stashed_draft_keeps_its_undo_history_apart_from_the_side_prompt() {
    let ctrl_s = |app: &mut TestApp| app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("draft");
    app.press(KeyCode::Esc);
    app.type_char('x');
    ctrl_s(&mut app);

    app.type_char('u');
    assert_eq!(
        app.state().prompt_text,
        "",
        "the side prompt has no history"
    );

    app.type_char('i');
    app.type_text("side");
    app.press(KeyCode::Esc);
    app.type_char('d');
    app.type_char('d');
    ctrl_s(&mut app);
    assert_eq!(app.state().prompt_text, "draf");

    app.type_char('u');
    assert_eq!(app.state().prompt_text, "draft");
}

#[test]
fn rewind_keeps_the_draft_below_the_rewound_prompt() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_submitted_turn("wrong prompt");
    app.type_text("my draft");

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    app.render_silent();

    assert!(!app.agent_running());
    assert_eq!(app.state().prompt_text, "wrong prompt\nmy draft");
}

#[test]
fn vim_prompt_mode_transitions() {
    let mut app = TestApp::builder().with_vim(true).build();
    assert_eq!(app.state().vim_mode, VimMode::Insert);
    app.type_text("foo");
    for (keys, expected) in [
        ("<Esc>", VimMode::Normal),
        ("i", VimMode::Insert),
        ("<Esc>", VimMode::Normal),
        ("a", VimMode::Insert),
        ("<Esc>", VimMode::Normal),
        ("v", VimMode::Visual),
        ("<Esc>", VimMode::Normal),
        ("V", VimMode::VisualLine),
        ("<Esc>", VimMode::Normal),
    ] {
        match keys {
            "<Esc>" => app.press(KeyCode::Esc),
            "V" => app.press_mod(KeyCode::Char('V'), KeyModifiers::SHIFT),
            key => app.type_text(key),
        }
        assert_eq!(app.state().vim_mode, expected, "after {keys}");
    }
    assert_eq!(app.state().prompt_text, "foo");
}

#[test]
fn vim_typing_in_normal_mode_does_not_append_to_buffer() {
    let mut app = TestApp::builder().with_vim(true).build();
    // Normal-mode 'h' / 'l' are motions, not characters - should not
    // land in the prompt buffer.
    app.press(KeyCode::Esc);
    app.type_text("hl");
    assert_eq!(app.state().prompt_text, "");
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn vim_pending_replace_owns_colon_and_slash_before_cmdline_and_search() {
    for key in [':', '/'] {
        let mut app = TestApp::builder().with_vim(true).build();
        app.type_text("abc");
        app.press(KeyCode::Esc);

        app.type_char('r');
        app.type_char(key);

        let state = app.state();
        assert_eq!(state.prompt_text, format!("ab{key}"));
        assert!(!state.cmdline_open);
        assert_eq!(state.vim_mode, VimMode::Normal);
    }
}

#[test]
fn vim_pending_find_owns_slash_before_search() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("a/b");
    app.press(KeyCode::Esc);
    app.type_char('0');

    app.type_char('f');
    app.type_char('/');

    let state = app.state();
    assert_eq!(state.prompt_text, "a/b");
    assert!(!state.cmdline_open);
    assert_eq!(state.vim_mode, VimMode::Normal);
}

#[test]
fn vim_pending_replace_owns_lua_keymap() {
    let mut app = TestApp::builder().with_vim(true).build();
    assert!(app.run_lua(r#"smelt.keymap.set("", "?", function() end)"#));
    app.type_text("abc");
    app.press(KeyCode::Esc);

    app.type_char('r');
    app.type_char('?');

    let state = app.state();
    assert_eq!(state.prompt_text, "ab?");
    assert_eq!(state.vim_mode, VimMode::Normal);
}

#[test]
fn vim_yy_yank_flash_expires_after_tick() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_char('i');
    app.type_text("hello");
    app.press(KeyCode::Esc);
    app.type_char('y');
    app.type_char('y');

    let now = app.core_probe().clock.instant_now();
    let flash = app.core_probe().clipboard.kill_ring.yank_flash_range(now);
    assert!(
        flash.is_some(),
        "yank flash range should be active right after yy"
    );

    // Advance past the 150ms flash window. If the clock chain is wired
    // correctly, the flash deadline now sits in the virtual past.
    app.feed_one(SourceEvent::Tick(300));
    let now = app.core_probe().clock.instant_now();
    let flash = app.core_probe().clipboard.kill_ring.yank_flash_range(now);
    assert!(
        flash.is_none(),
        "flash should expire after Tick past the window"
    );
}

#[test]
fn vim_delete_to_paragraph_end_takes_whole_lines() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("one\ntwo\n\nthree");
    app.press(KeyCode::Esc);
    app.type_text("{{d}");
    assert_eq!(app.state().prompt_text, "\nthree");
}

#[test]
fn vim_yiw_in_viewer_flashes_and_keeps_the_cursor_at_the_word_start() {
    let mut app = TestApp::builder().with_vim(true).build();
    let leaf = app.open_readonly_overlay_fixture(vec!["alpha beta gamma".into()], None);
    app.render_silent();

    app.type_text("wl");
    app.type_text("yiw");

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "beta"
    );
    let win = app.ui_probe().win(leaf).expect("overlay window");
    assert_eq!(win.cpos(), 6, "yiw leaves the cursor at the word start");
    assert!(win.byte_yank_flash_until().is_some());
}

#[test]
fn transcript_yiw_flashes_and_keeps_the_cursor_at_the_word_start() {
    let mut app = row_document_transcript_app(100, true);
    app.type_text("gg");
    app.render_silent();
    let lines = transcript_buffer_lines(&app, 400);
    let row = lines
        .iter()
        .position(|line| line.contains("row 003 alpha beta"))
        .expect("row 003");
    let word_start = lines[row].find("alpha").unwrap();
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);

    app.type_text("0wwl");
    app.type_text("yiw");
    app.render_silent();

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "alpha"
    );
    let cursor = app.transcript_window().row_cursor.unwrap();
    assert_eq!(cursor.row as usize, row);
    assert_eq!(cursor.byte_col, word_start);
    let flash = app
        .transcript_window()
        .document_view
        .yank_flash
        .expect("yank flash");
    assert_eq!(flash.range.start.byte_col, word_start);
    assert_eq!(flash.range.end.byte_col, word_start + "alpha".len());
}

#[test]
fn transcript_paragraph_motions_land_on_blank_rows() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    for i in 0..40 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("para {i} one\nstill {i}\n\npara {i} two").into(),
        });
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.render_silent();
    let lines = transcript_buffer_lines(&app, 400);

    app.type_text("}");
    let first = app.transcript_window().row_cursor.unwrap().row as usize;
    assert!(
        lines[first].trim().is_empty(),
        "closing brace lands on a blank row"
    );
    assert!(first > 0);

    app.type_text("}");
    let second = app.transcript_window().row_cursor.unwrap().row as usize;
    assert!(second > first && lines[second].trim().is_empty());

    app.type_text("{");
    assert_eq!(
        app.transcript_window().row_cursor.unwrap().row as usize,
        first
    );
}

#[test]
fn transcript_cursor_stays_visible_on_the_timestamp_row_at_the_top() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(100, 24);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "give me a tour".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: Some(1_700_000_000_000),
    });
    for i in 0..6 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("para {i} one\n\npara {i} two line").into(),
        });
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);

    app.type_text("gg");
    let frame = app.render_to_frame();
    let cursor_rows: Vec<usize> = frame
        .styles_text()
        .lines()
        .filter(|line| line.contains("bg=White"))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect();
    assert_eq!(cursor_rows, vec![0], "gg draws the cursor on the top row");
}

fn transcript_cursor(app: &TestApp) -> (usize, usize) {
    let cursor = app.transcript_window().row_cursor.unwrap();
    (cursor.row as usize, cursor.byte_col)
}

fn transcript_row_of(app: &TestApp, needle: &str) -> usize {
    transcript_buffer_lines(app, 400)
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no transcript row contains {needle:?}"))
}

fn transcript_at(rows: usize, needle: &str) -> (TestApp, usize) {
    let mut app = row_document_transcript_app(rows, true);
    app.type_text("gg");
    app.render_silent();
    let row = transcript_row_of(&app, needle);
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);
    (app, row)
}

#[test]
fn transcript_big_word_motions_and_word_end_backward() {
    let (mut app, row) = transcript_at(100, "row 003 alpha beta");
    app.type_text("0");
    app.type_text("2W");
    assert_eq!(transcript_cursor(&app), (row, "row 003 ".len()));
    app.type_text("ge");
    assert_eq!(transcript_cursor(&app), (row, "row 00".len()));
    app.type_text("gE");
    assert_eq!(transcript_cursor(&app), (row, "ro".len()));
    app.type_text("E");
    assert_eq!(transcript_cursor(&app), (row, "row 00".len()));
    app.type_text("$B");
    assert_eq!(transcript_cursor(&app), (row, "row 003 alpha ".len()));
}

#[test]
fn transcript_ge_continues_onto_the_previous_row() {
    let (mut app, row) = transcript_at(100, "row 003 alpha beta");
    // As in vim, an empty row is a word of its own, so `ge` stops on the blank
    // row between blocks before reaching the previous block's last word.
    app.type_text("0ge");
    let (blank_row, _) = transcript_cursor(&app);
    assert!(blank_row < row);
    assert!(transcript_buffer_lines(&app, 400)[blank_row].is_empty());
    app.type_text("ge");
    let (prev_row, col) = transcript_cursor(&app);
    assert!(prev_row < blank_row);
    assert!(transcript_buffer_lines(&app, 400)[prev_row].contains("row 002 alpha beta"));
    assert_eq!(col, "row 002 alpha bet".len());
}

#[test]
fn transcript_find_motions_repeat_with_semicolon_and_comma() {
    let (mut app, row) = transcript_at(100, "row 003 alpha beta");
    app.type_text("0fa");
    assert_eq!(transcript_cursor(&app), (row, "row 003 ".len()));
    app.type_text(";");
    assert_eq!(transcript_cursor(&app), (row, "row 003 alph".len()));
    app.type_text(",");
    assert_eq!(transcript_cursor(&app), (row, "row 003 ".len()));
    app.type_text("0tb");
    assert_eq!(transcript_cursor(&app), (row, "row 003 alpha ".len() - 1));
    app.type_text("$Fl");
    assert_eq!(transcript_cursor(&app), (row, "row 003 a".len()));
    app.type_text("$Tl");
    assert_eq!(transcript_cursor(&app), (row, "row 003 al".len()));
}

#[test]
fn transcript_yank_to_a_found_character() {
    let (mut app, row) = transcript_at(100, "row 003 alpha beta");
    app.type_text("0yfa");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "row 003 a"
    );
    assert_eq!(transcript_cursor(&app), (row, 0));
    app.type_text("yta");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "row 003 "
    );
    app.type_text("$yFl");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "lpha bet"
    );
}

#[test]
fn transcript_percent_jumps_between_brackets_across_rows() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "call(one, [two])\nfn open {\n    body\n}\n".into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.render_silent();
    let call = transcript_row_of(&app, "call(one");
    move_transcript_cursor_to_row(&mut app, call as crate::smelt_edit::RowIndex);

    app.type_text("0%");
    assert_eq!(transcript_cursor(&app), (call, "call(one, [two]".len()));
    app.type_text("%");
    assert_eq!(transcript_cursor(&app), (call, "call".len()));

    app.type_text("0f(y%");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "(one, [two])"
    );

    let open = transcript_row_of(&app, "fn open");
    move_transcript_cursor_to_row(&mut app, open as crate::smelt_edit::RowIndex);
    app.type_text("$%");
    let close = transcript_row_of(&app, "}");
    assert_eq!(transcript_cursor(&app).0, close);
}

#[test]
fn transcript_screen_motions_pick_visible_rows() {
    let mut app = row_document_transcript_app(100, true);
    move_transcript_cursor_to_row(&mut app, 60);
    app.type_text("zt");
    app.render_silent();
    let top = app.transcript_window().scroll_top() as usize;
    let height = app.transcript_window().viewport.unwrap().rect.height as usize;
    // The column stays, as nvim's 'nostartofline' keeps it; blank rows
    // between blocks hold the cursor at 0.
    app.type_text("0w");
    let column = transcript_cursor(&app).1;
    assert!(column > 0);
    let mut kept = 0;
    let mut at = |app: &TestApp, row: usize| {
        let cursor = transcript_cursor(app);
        assert_eq!(cursor.0, row);
        assert!(cursor.1 == column || cursor.1 == 0, "column on row {row}");
        kept += usize::from(cursor.1 == column);
    };

    app.type_text("L");
    at(&app, top + height - 1);
    app.type_text("H");
    at(&app, top);
    app.type_text("M");
    at(&app, top + (height - 1) / 2);
    app.type_text("2L");
    at(&app, top + height - 2);
    app.type_text("3H");
    at(&app, top + 2);
    assert!(kept > 0, "some visible rows have text");
}

#[test]
fn transcript_zt_and_zb_place_the_cursor_row_at_the_viewport_edges() {
    let mut app = row_document_transcript_app(100, true);
    let row = 60;
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);
    app.type_text("zt");
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top() as usize, row);
    let height = app.transcript_window().viewport.unwrap().rect.height as usize;
    app.type_text("zb");
    app.render_silent();
    assert_eq!(
        app.transcript_window().scroll_top() as usize,
        row + 1 - height
    );
    app.type_text("zz");
    app.render_silent();
    assert_eq!(
        app.transcript_window().scroll_top() as usize,
        row - height / 2
    );
}

#[test]
fn vim_word_end_backward_moves_the_prompt_cursor_and_takes_operators() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("alpha beta  gamma");
    app.press(KeyCode::Esc);

    app.type_text("ge");
    assert_eq!(app.prompt_cpos(), "alpha beta  ".len() - 3);
    app.type_text("ge");
    assert_eq!(app.prompt_cpos(), "alph".len());
    app.type_text("ge");
    assert_eq!(app.prompt_cpos(), 0);
    app.type_text("$gE");
    assert_eq!(app.prompt_cpos(), "alpha beta".len() - 1);

    app.type_text("$dge");
    assert_eq!(app.state().prompt_text, "alpha bet");
}

#[test]
fn vim_gj_and_gk_follow_wrapped_prompt_rows() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(20, 12);
    let text = "aaaa bbbb cccc dddd eeee ffff gggg hhhh";
    app.type_text(text);
    app.press(KeyCode::Esc);
    app.render_silent();
    app.type_text("0");

    app.type_text("gj");
    let first = app.prompt_cpos();
    assert!(
        first > 0 && first < text.len(),
        "gj lands on the next row: {first}"
    );
    app.type_text("gj");
    assert!(app.prompt_cpos() > first);
    app.type_text("gk");
    assert_eq!(app.prompt_cpos(), first);
    app.type_text("gkgk");
    assert_eq!(app.prompt_cpos(), 0);
}

#[test]
fn vim_screen_motions_use_the_visible_prompt_rows() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(40, 16);
    app.type_text("line 0");
    for n in 1..30 {
        app.press(KeyCode::Esc);
        app.type_text(&format!("oline {n}"));
    }
    app.press(KeyCode::Esc);
    app.render_silent();
    let line = |app: &TestApp| {
        app.state().prompt_text[..app.prompt_cpos()]
            .matches('\n')
            .count()
    };
    assert_eq!(line(&app), 29);

    app.type_text("H");
    let top = line(&app);
    assert!(
        top > 0 && top < 29,
        "H stops at the first visible row: {top}"
    );
    app.type_text("L");
    assert_eq!(line(&app), 29);
    app.type_text("M");
    let middle = line(&app);
    assert!(top < middle && middle < 29, "M lies between: {middle}");

    app.type_text("dH");
    let lines = app.state().prompt_text.lines().count();
    assert_eq!(lines, 30 - (middle - top + 1));
}

#[test]
fn prompt_gv_reselects_the_last_visual_selection() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("alpha beta gamma");
    app.press(KeyCode::Esc);
    app.type_text("0viw");
    app.press(KeyCode::Esc);
    app.type_text("$gvy");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "alpha"
    );
    assert_eq!(app.prompt_cpos(), 0);
}

#[test]
fn transcript_gv_reselects_the_last_visual_selection() {
    let mut app = row_document_transcript_app(100, true);
    app.type_text("gg");
    app.render_silent();
    let lines = transcript_buffer_lines(&app, 400);
    let row = lines
        .iter()
        .position(|line| line.contains("row 003 alpha beta"))
        .expect("row 003");
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);

    app.type_text("0wwviw");
    app.press(KeyCode::Esc);
    app.type_text("jgvy");
    app.render_silent();

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "alpha"
    );
}

#[test]
fn viewer_gv_reselects_the_last_visual_selection() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.open_readonly_overlay_fixture(vec!["alpha beta gamma".into()], None);
    app.render_silent();

    app.type_text("wviw");
    app.press(KeyCode::Esc);
    app.type_text("$gvy");

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "beta"
    );
}

#[test]
fn transcript_visual_yank_stops_at_wrap() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(48, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron"
            .into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    let row = transcript_row_of(&app, "alpha");
    let lines = transcript_buffer_lines(&app, 16);
    assert!(!lines[row].contains("omicron"));
    for keys in ["0v$y", "$v0y", "Vy", "yy"] {
        move_transcript_cursor_to_row(&mut app, row as _);
        app.type_text("0vy");
        assert_eq!(
            app.core_probe().clipboard.kill_ring.last_clipboard_write(),
            Some("a")
        );
        app.type_text(keys);
        assert_eq!(
            app.core_probe().clipboard.kill_ring.last_clipboard_write(),
            Some(lines[row].as_str()),
            "{keys}"
        );
    }
}

#[test]
fn transcript_visual_yank_crosses_diagram_and_math_boundaries() {
    for source in [
        "```mermaid\nflowchart LR\n  A[Start] --> B[Done]\n```",
        "\\[\n\\frac{a}{b}\n\\]",
    ] {
        let mut app = TestApp::builder().with_vim(true).build();
        app.set_terminal_size(80, 30);
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("before\n\n{source}\n\nafter").into(),
        });
        app.render_silent();
        app.focus_transcript();
        app.configure_transcript_vim(true, VimMode::Normal);
        let before = transcript_row_of(&app, "before");
        let after = transcript_row_of(&app, "after");
        let middle = (before + after) / 2;
        for (from, to, expected) in [
            (before, middle, format!("before\n\n{source}")),
            (middle, middle, source.to_owned()),
            (after, middle, format!("{source}\n\nafter")),
            (before, after, format!("before\n\n{source}\n\nafter")),
        ] {
            move_transcript_cursor_to_row(&mut app, from as _);
            app.type_text(&format!("V{}Gy", to + 1));
            assert_eq!(
                app.core_probe().clipboard.kill_ring.last_clipboard_write(),
                Some(expected.as_str()),
                "{source}: {from} to {to}"
            );
        }
    }
}

#[test]
fn transcript_linewise_yank_includes_last_row() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "first\n\nlast".into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("ggVGy");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some("first\n\nlast")
    );
}

fn transcript_with_code_block() -> (TestApp, usize) {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "intro\n\n```rust\nfn main() {}\nlet x = 1;\n```\n\noutro\n".into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.render_silent();
    let row = transcript_row_of(&app, "fn main");
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);
    (app, row)
}

#[test]
fn transcript_yank_in_code_block_copies_the_code() {
    let (mut app, _) = transcript_with_code_block();
    app.type_text("yic");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "fn main() {}\nlet x = 1;"
    );
}

#[test]
fn transcript_yank_around_code_block_copies_fenced_markdown() {
    let (mut app, _) = transcript_with_code_block();
    app.type_text("yac");
    let copied = app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_string();
    assert!(
        copied.starts_with("```rust\nfn main() {}\nlet x = 1;\n```"),
        "{copied:?}"
    );
}

#[test]
fn transcript_visual_code_block_selects_only_the_code() {
    let (mut app, row) = transcript_with_code_block();
    app.type_text("vic");
    assert_eq!(app.transcript_window().vim_mode, VimMode::Visual);
    app.type_text("y");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "fn main() {}\nlet x = 1;"
    );
    assert_eq!(transcript_cursor(&app).0, row);
}

#[test]
fn transcript_code_block_object_looks_ahead_from_prose() {
    let (mut app, row) = transcript_with_code_block();
    let intro = transcript_row_of(&app, "intro");
    move_transcript_cursor_to_row(&mut app, intro as crate::smelt_edit::RowIndex);
    app.type_text("yic");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "fn main() {}\nlet x = 1;"
    );
    assert_eq!(transcript_cursor(&app).0, row);
}

#[test]
fn transcript_code_block_object_finds_nothing_after_the_last_block() {
    let (mut app, _) = transcript_with_code_block();
    let outro = transcript_row_of(&app, "outro");
    move_transcript_cursor_to_row(&mut app, outro as crate::smelt_edit::RowIndex);
    app.type_text("yic");
    assert_eq!(app.core_probe().clipboard.kill_ring.current().text(), "");
}

#[test]
fn transcript_pair_object_looks_ahead_on_the_line() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "intro\n\nsee the docs (chapter two) first\n".into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.render_silent();
    let row = transcript_row_of(&app, "see the docs");
    move_transcript_cursor_to_row(&mut app, row as crate::smelt_edit::RowIndex);
    app.type_text("0yi(");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "chapter two"
    );
    let cursor = transcript_cursor(&app);
    assert_eq!(cursor.0, row);
    assert!(cursor.1 > 0, "the cursor moves to the pair: {cursor:?}");
}

#[test]
fn transcript_yank_into_a_named_register_keeps_the_clipboard() {
    let (mut app, _) = transcript_at(100, "row 003 alpha beta");
    app.type_text("0yiw");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some("row")
    );
    app.type_text("w\"ayiw");
    let ring = &app.core_probe().clipboard.kill_ring;
    let register = |name| ring.register(name).map(|(text, lw)| (text.text(), lw));
    assert_eq!(register('a'), Some(("003", false)));
    assert_eq!(ring.current().text(), "003");
    assert_eq!(ring.last_clipboard_write(), Some("row"));
    assert_eq!(register('0'), Some(("row", false)));
    app.type_text("w\"_yiw");
    assert_eq!(app.core_probe().clipboard.kill_ring.current().text(), "003");
}

#[test]
fn transcript_marks_return_to_where_they_were_set() {
    let (mut app, row) = transcript_at(100, "row 003 alpha beta");
    app.type_text("wma");
    let marked = (row, "row ".len());
    assert_eq!(transcript_cursor(&app), marked);
    app.type_text("40j");
    let below = transcript_cursor(&app);
    assert_ne!(below, marked);
    app.type_text("'a");
    assert_eq!(transcript_cursor(&app), marked);
    app.type_text("``");
    assert_eq!(transcript_cursor(&app), below);
    app.type_text("`b");
    assert_eq!(transcript_cursor(&app), below, "an unset mark stays put");
}

#[test]
fn line_delete_in_insert_mode_is_its_own_undo_step() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("hello world");
    app.press_mod(KeyCode::Backspace, KeyModifiers::SUPER);
    assert_eq!(app.state().prompt_text, "");

    app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
    assert_eq!(app.state().prompt_text, "hello world");

    app.type_text(" again");
    app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.press(KeyCode::Esc);
    app.type_char('u');
    assert_eq!(app.state().prompt_text, "hello world again");
}

#[test]
fn the_first_insert_session_undoes_to_an_empty_prompt() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("hello");
    app.press(KeyCode::Esc);
    app.type_char('u');
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn an_insert_session_without_edits_leaves_no_undo_step() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("hello");
    app.press(KeyCode::Esc);
    app.type_char('i');
    app.press(KeyCode::Esc);
    app.type_char('u');
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn a_change_and_the_text_typed_after_it_undo_together() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("hello world");
    app.press(KeyCode::Esc);
    app.type_text("bcwthere");
    app.press(KeyCode::Esc);
    assert_eq!(app.state().prompt_text, "hello there");
    app.type_char('u');
    assert_eq!(app.state().prompt_text, "hello world");
}

/// A focused read-only dialog window over the lines of the Lua list `lines`.
/// The buffer is the Lua global `viewer_buf`.
fn open_viewer(app: &mut TestApp, lines: &str) -> crate::smelt_edit::WinId {
    assert!(app.run_lua(&format!(
        r#"
        viewer_buf = smelt.buf.new({{ readonly = true }})
        viewer_buf:set_lines({lines})
        local leaf = smelt.ui.text({{ buf = viewer_buf, interactive = true }})
        smelt.dialog.new({{
          title = "viewer",
          height = 8,
          panels = {{ {{ leaf, height = "fill" }} }},
        }})
        "#
    )));
    app.render_silent();
    app.ui_probe().focus().expect("viewer focused")
}

/// The text on screen where the cursor of viewer `win` is.
fn viewer_cursor_row(app: &mut TestApp, win: crate::smelt_edit::WinId) -> String {
    let frame = app.render_to_frame();
    let win = app.ui_probe().win(win).expect("viewer");
    let rect = win.viewport.expect("viewport").rect;
    let row = win
        .cursor_abs_row()
        .checked_sub(win.scroll_top())
        .filter(|row| *row < rect.height.into())
        .expect("cursor is on screen");
    let text = frame.text();
    let line = text.lines().nth(usize::from(rect.y) + row as usize);
    line.unwrap_or_default().trim().to_string()
}

#[test]
fn viewer_motions_reach_every_line_of_wrapped_text_without_vim() {
    let mut app = TestApp::builder().build();
    let lines =
        r#"{ ("a"):rep(300), "second", ("b"):rep(300), "fourth", ("c"):rep(300), "sixth" }"#;
    let win = open_viewer(&mut app, lines);

    app.press(KeyCode::Down);
    assert_eq!(viewer_cursor_row(&mut app, win), "second");
    app.press(KeyCode::Down);
    app.press(KeyCode::Down);
    assert_eq!(viewer_cursor_row(&mut app, win), "fourth");
    app.press_mod(KeyCode::Down, KeyModifiers::SUPER);
    assert_eq!(viewer_cursor_row(&mut app, win), "sixth");
    app.press(KeyCode::Up);
    app.press(KeyCode::Up);
    assert_eq!(viewer_cursor_row(&mut app, win), "fourth");
}

#[test]
fn viewer_motions_follow_a_buffer_that_changes_after_the_first_key() {
    let mut app = TestApp::builder().build();
    let win = open_viewer(&mut app, r#"{ "one", "two", "three" }"#);
    app.press(KeyCode::Down);
    assert_eq!(viewer_cursor_row(&mut app, win), "two");

    assert!(app.run_lua(
        r#"
        local lines = {}
        for i = 1, 60 do lines[i] = "line " .. i end
        viewer_buf:set_lines(lines)
        "#
    ));
    app.press_mod(KeyCode::Down, KeyModifiers::SUPER);
    assert_eq!(viewer_cursor_row(&mut app, win), "line 60");
}

/// Shift+key selections cover the character under the cursor at both ends, in
/// a buffer viewer as in the transcript, with Vim on or off.
#[test]
fn shift_selections_of_a_viewer_copy_what_they_highlight() {
    use KeyCode::{Char, Down, End, Left, Right, Up};
    type Keys<'a> = &'a [(KeyCode, KeyModifiers)];
    let (none, shift, alt) = (KeyModifiers::NONE, KeyModifiers::SHIFT, KeyModifiers::ALT);
    let first = "row 000 alpha beta";
    let cases: [(Keys, Option<&str>); 9] = [
        (&[], None),
        (&[(Right, shift)], Some("ro")),
        (&[(Right, shift), (Right, shift)], Some("row")),
        (&[(End, none), (Left, shift)], Some("ta")),
        (&[(End, shift)], Some(first)),
        (&[(Right, alt | shift)], Some("row 0")),
        // The second line is empty.
        (&[(Down, shift)], Some(first)),
        (&[(Right, shift), (Down, shift)], Some(first)),
        (&[(Down, shift), (Up, shift)], Some("r")),
    ];
    for vim in [false, true] {
        for transcript in [false, true] {
            for (keys, expected) in cases {
                let mut app = if transcript {
                    let mut app = super::row_document_transcript_app(100, vim);
                    app.press_mod(Up, KeyModifiers::SUPER);
                    app
                } else {
                    let mut app = TestApp::builder().with_vim(vim).build();
                    open_viewer(
                        &mut app,
                        r#"{ "row 000 alpha beta", "", "row 001 alpha beta" }"#,
                    );
                    app
                };
                for (code, modifiers) in keys {
                    app.press_mod(*code, *modifiers);
                }
                app.press_mod(Char('c'), KeyModifiers::SUPER);
                assert_eq!(
                    app.core_probe().clipboard.kill_ring.last_clipboard_write(),
                    expected,
                    "{keys:?} with vim {vim} in the transcript {transcript}"
                );
            }
        }
    }
}
