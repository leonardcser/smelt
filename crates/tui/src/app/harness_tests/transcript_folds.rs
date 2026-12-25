use super::transcript_selection::resumed_sparse_selection_app;
use super::*;
use protocol::TurnEvent;
use smelt_transcript::transcript_model::ViewState;

fn finish_tool(app: &mut TestApp, call_id: &str, name: &str, content: &str) {
    let invocation_id = app.tool_started(call_id, name, std::collections::HashMap::new());
    app.tool_finished(
        invocation_id,
        call_id,
        protocol::ToolOutcome::new(content.into(), false, None),
        Some(1),
    );
}

fn focus_transcript_in_normal_mode(app: &mut TestApp) {
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_char('g');
    app.type_char('g');
    app.render_silent();
}

#[test]
fn compaction_draft_rejection_clears_queued_preview() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    for index in 0..20 {
        app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
            format!("history {index}"),
        )));
    }
    app.set_context_token_baseline_for_harness(Some(500));
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let id = app
        .pending_ask_id()
        .expect("compaction registered callbacks");
    app.dispatch_engine_event(EngineEvent::EngineAskDelta {
        id,
        delta: "rejected summary".into(),
    });
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    assert!(app.render_to_frame().text().contains("rejected summary"));
    app.tui
        .queue_engine_continuation(EngineEvent::EngineAskDelta {
            id,
            delta: " rejected queued".into(),
        });
    app.dispatch_engine_event(EngineEvent::EngineAskDraftRejected { id });
    app.tui
        .queue_engine_continuation(EngineEvent::EngineAskDelta {
            id,
            delta: "recovered summary".into(),
        });
    while !app.tui.transcript_work.is_empty() {
        app.tui.apply_pending_transcript_work();
    }
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("recovered summary"));
    assert!(!frame.contains("rejected"));
    assert_eq!(app.pending_ask_id(), Some(id));
    app.assert_invariants();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collapsing_group_while_compacting_keeps_cursor_on_group() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 30);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u0")));
    app.push_assistant_text("a0");
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.start_turn(1);
    finish_tool(&mut app, "read-1", "read_file", "first\nsecond\nthird");
    finish_tool(&mut app, "grep-1", "grep", "one.rs\ntwo.rs");
    assert!(app.finish_turn());
    app.set_context_token_baseline_for_harness(Some(500));
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    assert!(app
        .conversation_probe()
        .transcript()
        .compaction_preview_id()
        .is_some());
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nkeep the active task".into(),
    });
    app.render_silent();
    focus_transcript_in_normal_mode(&mut app);

    let collapsed = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("collapsed group at cursor");
    assert_eq!(collapsed.view_state, ViewState::Collapsed);

    app.press(KeyCode::Enter);
    app.render_silent();
    let expanded = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("expanded group at cursor");
    assert_eq!(expanded.id, collapsed.id);
    assert_eq!(expanded.view_state, ViewState::Expanded);
    assert!(expanded.rows > collapsed.rows);

    for _ in 1..expanded.rows {
        app.type_char('j');
    }
    app.render_silent();
    assert_eq!(
        transcript_row_cursor_row(&app),
        expanded.first_row + expanded.rows - 1
    );

    app.press(KeyCode::Enter);
    app.render_silent();

    let cursor_row = transcript_row_cursor_row(&app);
    let current = app
        .tui
        .transcript_node_at_row(cursor_row)
        .expect("node at cursor after collapse");
    assert_eq!(current.id, collapsed.id);
    assert_eq!(current.view_state, ViewState::Collapsed);
    assert!(cursor_row >= current.first_row);
    assert!(cursor_row < current.first_row + current.rows);

    app.type_char('z');
    app.type_char('a');
    app.render_silent();
    let reopened = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("reopened group at cursor");
    assert_eq!(reopened.id, collapsed.id);
    assert_eq!(reopened.view_state, ViewState::Expanded);

    app.type_char('z');
    app.type_char('M');
    app.render_silent();
    let closed_all_row = transcript_row_cursor_row(&app);
    let closed_all_total_rows = transcript_total_rows(&app);
    let closed_all = app
        .tui
        .transcript_node_at_row(closed_all_row)
        .unwrap_or_else(|| {
            panic!(
                "group at cursor after closing all folds: row {closed_all_row} of {closed_all_total_rows}"
            )
        });
    assert_eq!(closed_all.id, collapsed.id);
    assert_eq!(closed_all.view_state, ViewState::Collapsed);

    app.type_char('z');
    app.type_char('R');
    app.render_silent();
    let opened_all = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("group at cursor after opening all folds");
    assert_eq!(opened_all.id, collapsed.id);
    assert_eq!(opened_all.view_state, ViewState::Expanded);
}

#[test]
fn expanding_streaming_preview_at_tail_holds_view_until_collapsed() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 12);
    assert!(app.run_lua(
        r#"
        smelt.keymap.set("n", "<space>", function()
            local transcript = smelt.transcript.win
            smelt.transcript.fold({ row = transcript:cursor() }, "toggle")
        end)
        "#
    ));
    for i in 0..20 {
        app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
            format!("history {i}"),
        )));
    }
    app.set_context_token_baseline_for_harness(Some(500));
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nkeep the active task\n\n# Progress\none\ntwo\nthree\nfour\nfive".into(),
    });
    app.follow_transcript_tail();
    app.render_silent();

    let total_before = transcript_total_rows(&app);
    let preview = app
        .tui
        .transcript_node_at_row(total_before.saturating_sub(1))
        .expect("streaming compaction preview at transcript tail");
    assert_eq!(preview.view_state, ViewState::Peek);
    let window = app.transcript_window();
    assert!(window.following_tail);
    let viewport = window.viewport.expect("transcript viewport");
    let click_row = viewport.rect.y.saturating_add(
        preview
            .first_row
            .saturating_sub(window.scroll_top)
            .min(viewport.rect.height.saturating_sub(1).into()) as u16,
    );
    let click_col = viewport
        .rect
        .x
        .saturating_add(viewport.gutter_width)
        .saturating_add(2);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row: click_row,
            column: click_col,
            modifiers: KeyModifiers::empty(),
        })));
    }
    assert!(
        !app.transcript_window().following_tail,
        "click should pin the viewport before the fold"
    );

    let (screen_row, id, _) = cursor_on_screen(&mut app);
    assert_eq!(id, preview.id);

    app.press(KeyCode::Char(' '));
    app.render_silent();
    assert_eq!(
        cursor_on_screen(&mut app),
        (screen_row, id, ViewState::Expanded)
    );
    assert!(!app.transcript_window().following_tail);

    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "\nsix\nseven".into(),
    });
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    app.render_silent();
    assert_eq!(
        cursor_on_screen(&mut app),
        (screen_row, id, ViewState::Expanded)
    );

    app.press(KeyCode::Char(' '));
    app.render_silent();
    assert_eq!(cursor_on_screen(&mut app).1, id);
    assert!(app.transcript_window().following_tail);
}

#[test]
fn collapsing_bottom_pinned_block_hides_jump_to_bottom_pill() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(true)
        .build();
    app.set_terminal_size(80, 12);
    for i in 0..20 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("history {i}").into(),
        });
    }
    let output = (0..80)
        .map(|line| format!("streamed output line {line:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    finish_tool(&mut app, "bottom-collapse", "bash", &output);
    app.render_silent();
    app.focus_transcript();
    assert!(app.run_lua("smelt.transcript.fold('all', 'open')"));
    app.type_char('G');
    app.render_silent();

    let before = app.transcript_window();
    let viewport = before.viewport.expect("expanded transcript viewport");
    assert!(before.following_tail);
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.bottom.win")
        .is_none());

    let row = viewport.rect.bottom().saturating_sub(1);
    let column = viewport
        .rect
        .x
        .saturating_add(viewport.gutter_width)
        .saturating_add(2);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row,
            column,
            modifiers: KeyModifiers::empty(),
        })));
    }
    assert!(
        !app.transcript_window().following_tail,
        "clicking the bottom row should exercise the pinned-at-bottom state"
    );

    app.press(KeyCode::Enter);
    app.render_silent();
    let collapsed = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("collapsed bottom tool at cursor");
    assert_eq!(collapsed.view_state, ViewState::Collapsed);
    app.focus_prompt();
    app.render_silent();

    let after = app.transcript_window();
    let viewport = after.viewport.expect("collapsed transcript viewport");
    let max_scroll = viewport
        .total_rows
        .saturating_sub(crate::smelt_edit::RowIndex::from(viewport.rect.height));
    assert_eq!(
        after.scroll_top, max_scroll,
        "collapsed viewport: {after:#?}"
    );
    assert!(
        app.ui_probe()
            .named_win("smelt.scroll_pills.bottom.win")
            .is_none(),
        "jump-to-bottom pill remained after collapsing the block at the transcript bottom: {after:#?}"
    );
}

#[test]
fn streaming_thinking_honors_peek_and_enter_toggles() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.start_turn(1);
    app.dispatch_engine_event(protocol::EngineEvent::Turn(
        TurnEvent::ReasoningPartStarted {
            id: "reasoning-1".into(),
            kind: protocol::ReasoningKind::Raw,
        },
    ));
    app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
        id: "reasoning-1".into(),
        kind: protocol::ReasoningKind::Raw,
        title: None,
        delta: concat!(
            "first line\nsecond line\nthird line\nfourth line\nfifth line\n",
            "sixth line\nseventh line\neighth line"
        )
        .into(),
    }));
    app.feed_one(SourceEvent::Tick(
        crate::app::test_harness::STREAM_REVEAL_LIMIT.as_millis() as u64,
    ));
    app.render_silent();

    focus_transcript_in_normal_mode(&mut app);
    let initial_peek = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("streaming thinking block at cursor");
    assert_eq!(initial_peek.view_state, ViewState::Peek);
    assert!(
        initial_peek.rows < 8,
        "streaming thinking should render its compact default before user interaction"
    );

    app.press(KeyCode::Enter);
    app.render_silent();
    let expanded = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("expanded streaming thinking block at cursor");
    assert_eq!(expanded.id, initial_peek.id);
    assert_eq!(expanded.view_state, ViewState::Expanded);
    assert!(expanded.rows > initial_peek.rows);

    app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
        id: "reasoning-1".into(),
        kind: protocol::ReasoningKind::Raw,
        title: None,
        delta: "\nninth line".into(),
    }));
    app.render_silent();
    let updated_expanded = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("updated streaming thinking block at cursor");

    app.press(KeyCode::Enter);
    app.render_silent();
    let restored_peek = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("streaming thinking block restored to peek at cursor");
    assert_eq!(restored_peek.id, initial_peek.id);
    assert_eq!(restored_peek.view_state, ViewState::Peek);
    assert!(
        restored_peek.rows < updated_expanded.rows,
        "returning streaming thinking to peek should reduce its rendered rows: expanded={}, peek={}",
        updated_expanded.rows,
        restored_peek.rows
    );

    app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
        id: "reasoning-1".into(),
        kind: protocol::ReasoningKind::Raw,
        title: None,
        delta: "\ntenth line".into(),
    }));
    app.render_silent();
    let updated_peek = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("updated streaming thinking block in peek state at cursor");
    assert_eq!(updated_peek.id, initial_peek.id);
    assert_eq!(updated_peek.view_state, ViewState::Peek);
    assert_eq!(updated_peek.rows, restored_peek.rows);

    app.press(KeyCode::Enter);
    app.render_silent();
    let reopened = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("reopened streaming thinking block at cursor");
    assert_eq!(reopened.id, initial_peek.id);
    assert_eq!(reopened.view_state, ViewState::Expanded);
    assert!(reopened.rows > updated_peek.rows);
}

#[test]
fn fold_keys_work_while_compaction_preview_is_streaming() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.set_context_token_baseline_for_harness(Some(500));
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nkeep the active task\n\n# Progress\none\ntwo\nthree\nfour\nfive".into(),
    });
    app.render_silent();

    focus_transcript_in_normal_mode(&mut app);
    app.type_char('G');
    app.render_silent();
    let preview = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("compaction preview at cursor");
    assert_eq!(preview.view_state, ViewState::Peek);

    app.press(KeyCode::Enter);
    app.render_silent();
    let expanded = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("expanded compaction preview at cursor");
    assert_eq!(expanded.id, preview.id);
    assert_eq!(expanded.view_state, ViewState::Expanded);

    app.type_char('z');
    app.type_char('c');
    app.render_silent();
    let collapsed = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("collapsed compaction preview at cursor");
    assert_eq!(collapsed.id, preview.id);
    assert_eq!(collapsed.view_state, ViewState::Collapsed);

    app.type_char('z');
    app.type_char('o');
    app.render_silent();
    let reopened = app
        .tui
        .transcript_node_at_row(transcript_row_cursor_row(&app))
        .expect("reopened compaction preview at cursor");
    assert_eq!(reopened.id, preview.id);
    assert_eq!(reopened.view_state, ViewState::Expanded);
}

#[test]
fn o_opens_the_full_output_of_the_block_under_the_cursor() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 40);
    assert!(app.run_lua("smelt.settings.transcript = { limits = { tool_output_rows = 3 } }"));
    app.start_turn(1);
    let output = (0..20)
        .map(|n| format!("\x1b[32mline {n:02}\x1b[0m\n"))
        .collect::<String>();
    finish_tool(&mut app, "call-1", "bash", &output);
    let transcript = app.render_to_frame().text();
    assert!(!transcript.contains("line 00"), "{transcript}");

    focus_transcript_in_normal_mode(&mut app);
    app.type_char('O');
    let frame = app.render_to_frame().text();
    for line in ["line 00", "line 10", "line 19"] {
        assert!(frame.contains(line), "{line} missing:\n{frame}");
    }
    assert!(!frame.contains("\x1b["), "{frame}");
    assert!(frame.contains("bash"), "{frame}");
}

#[test]
fn folds_survive_the_window_moving_away_and_back() {
    use smelt_view::transcript_buf::{FoldAction, FoldActivation};

    let (mut app, _dir) = resumed_sparse_selection_app();
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);
    let row = transcript_row_cursor_row(&app);
    let before = app.tui.transcript_node_at_row(row).expect("node at cursor");
    assert!(app.tui.fold_transcript_node_at_row(
        row,
        FoldAction::Toggle,
        FoldActivation::AnyNodeRow
    ));
    app.render_silent();
    let folded = app.tui.transcript_node_at_row(row).expect("folded node");
    assert_eq!(folded.id, before.id);
    assert_ne!(folded.view_state, before.view_state);
    let block = before.id.as_block_id().expect("record block node");

    for key in ['g', 'g'] {
        app.type_char(key);
    }
    app.render_silent();
    assert!(
        !app.conversation_probe()
            .transcript()
            .history()
            .contains(block),
        "the window must leave the folded block"
    );

    app.type_char('G');
    app.render_silent();
    let last = transcript_row_cursor_row(&app);
    let back = (0..=last)
        .rev()
        .filter_map(|row| app.tui.transcript_node_at_row(row))
        .find(|node| node.id == before.id)
        .expect("folded node back near the tail");
    assert_eq!(back.view_state, folded.view_state);
}

/// The cursor's screen row, and the node under it with its view state.
fn cursor_on_screen(
    app: &mut TestApp,
) -> (u64, smelt_view::transcript_scene::RenderNodeId, ViewState) {
    let row = transcript_row_cursor_row(app);
    let node = app.tui.transcript_node_at_row(row).expect("node at cursor");
    (
        row - app.transcript_window().scroll_top,
        node.id,
        node.view_state,
    )
}

#[test]
fn toggling_a_block_keeps_the_cursor_on_it_at_the_same_screen_row() {
    for (blocks_after, rows_up, follows_when_closed) in
        [(0, 0, true), (0, 1, true), (2, 5, true), (30, 61, false)]
    {
        let mut app = TestApp::builder().with_vim(true).build();
        app.set_terminal_size(80, 30);
        let text = |content: String| smelt_transcript::transcript_model::Block::Text {
            content: content.into(),
        };
        for i in 0..20 {
            app.push_transcript_block(text(format!("before {i}")));
        }
        app.start_turn(1);
        let command = (0..8)
            .map(|i| format!("echo step-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let invocation = app.tool_started(
            "call-1",
            "bash",
            std::collections::HashMap::from([("command".into(), serde_json::json!(command))]),
        );
        app.tool_finished(
            invocation,
            "call-1",
            protocol::ToolOutcome::new("ok".into(), false, None),
            Some(1),
        );
        assert!(app.finish_turn());
        for i in 0..blocks_after {
            app.push_transcript_block(text(format!("after {i}")));
        }
        app.render_silent();
        app.focus_transcript();
        app.configure_transcript_vim(true, VimMode::Normal);
        app.type_char('G');
        app.render_silent();
        for _ in 0..rows_up {
            app.type_char('k');
            app.render_silent();
        }

        let case = format!("{blocks_after} blocks after, {rows_up} rows up");
        let (screen_row, id, closed) = cursor_on_screen(&mut app);
        assert_eq!(closed, ViewState::Peek, "{case}");
        for _ in 0..3 {
            app.press(KeyCode::Enter);
            app.render_silent();
            assert_eq!(
                cursor_on_screen(&mut app),
                (screen_row, id, ViewState::Expanded),
                "{case}"
            );
            assert!(!app.transcript_window().following_tail, "{case}");

            app.press(KeyCode::Enter);
            app.render_silent();
            assert_eq!(
                cursor_on_screen(&mut app),
                (screen_row, id, closed),
                "{case}"
            );
            assert_eq!(
                app.transcript_window().following_tail,
                follows_when_closed,
                "{case}"
            );
        }
    }
}

#[test]
fn folding_all_blocks_at_the_tail_keeps_the_cursor_on_its_block() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 24);
    app.start_turn(1);
    for call in ["call-1", "call-2", "call-3"] {
        let output = (0..12)
            .map(|line| format!("{call} line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        finish_tool(&mut app, call, "bash", &output);
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("after {call}").into(),
        });
    }
    assert!(app.finish_turn());
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    for key in ['z', 'R', 'G', 'k', 'k', 'k'] {
        app.type_char(key);
        app.render_silent();
    }
    let (_, id, view_state) = cursor_on_screen(&mut app);
    assert_eq!(view_state, ViewState::Expanded);

    for (key, expected) in [
        ('M', ViewState::Collapsed),
        ('R', ViewState::Expanded),
        ('M', ViewState::Collapsed),
    ] {
        app.type_char('z');
        app.type_char(key);
        app.render_silent();
        let (_, now, view_state) = cursor_on_screen(&mut app);
        assert_eq!((now, view_state), (id, expected), "z{key}");
    }
}

#[test]
fn folding_a_partly_loaded_transcript_holds_the_cursor_line() {
    let (mut app, _dir) = resumed_sparse_selection_app();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_char('G');
    app.render_silent();
    for step in 0..40 {
        for _ in 0..7 {
            app.type_char('k');
        }
        app.render_silent();
        let (screen_row, id, _) = cursor_on_screen(&mut app);
        let folds = if step % 2 == 0 {
            ["zR", "zM"]
        } else {
            ["za", "za"]
        };
        for fold in folds {
            for key in fold.chars() {
                app.type_char(key);
            }
            app.render_silent();
            let (now, node, _) = cursor_on_screen(&mut app);
            assert_eq!((now, node), (screen_row, id), "step {step}, {fold}");
        }
    }
}
