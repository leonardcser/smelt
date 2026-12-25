use super::*;

#[test]
fn window_row_methods_reject_the_prompt_and_keep_its_cursor() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(r#"smelt.prompt.set_text("hel\nlo")"#));
    app.render();
    app.run_lua_result(
        r#"
        for _, method in ipairs({ "set_cursor", "reveal" }) do
            local ok, err = pcall(smelt.prompt.win[method], smelt.prompt.win, 1)
            assert(not ok and tostring(err):find("smelt.prompt.set_cursor", 1, true), tostring(err))
        end
        "#,
    )
    .unwrap();
    app.type_text("!");
    assert_eq!(app.state().prompt_text, "hel\nlo!");
}

#[test]
fn prompt_bottom_chrome_click_focuses_prompt() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "transcript content".into(),
    });
    app.render_silent();

    let transcript_rect = app
        .ui_probe()
        .split_rect(crate::app::TRANSCRIPT_WIN)
        .expect("transcript rect after render");
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: transcript_rect.y,
        column: transcript_rect.x,
        modifiers: KeyModifiers::empty(),
    })));
    assert_eq!(app.state().app_focus, AppFocus::Content);

    let bottom_win = app
        .ui_probe()
        .named_win("smelt.prompt.bottom")
        .expect("default prompt bottom bar window");
    let bottom_rect = app
        .ui_probe()
        .split_rect(bottom_win)
        .expect("bottom prompt chrome rect after render");
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: bottom_rect.y,
        column: bottom_rect.x,
        modifiers: KeyModifiers::empty(),
    })));

    assert_eq!(app.state().app_focus, AppFocus::Prompt);
    assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));
}

#[test]
fn top_scroll_pill_click_preserves_focus_and_cursor_and_advances_target() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_ephemeral(true).build();
    app.set_terminal_size(80, 16);
    for turn in 0..4 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
            text: format!("user turn {turn}"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: (0..18)
                .map(|line| format!("assistant turn {turn} line {line:02}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
    }
    app.render_silent();
    app.focus_prompt();
    app.render_silent();

    let cursor_before = app.transcript_window().document_view_state().cursor;

    for click in 1..=2 {
        let top_win = app
            .ui_probe()
            .named_win("smelt.scroll_pills.top.win")
            .expect("visible top scroll pill");
        let label_before = top_scroll_pill_label(&app).expect("top scroll pill label before click");
        let pill_rect = app
            .ui_probe()
            .win(top_win)
            .and_then(|win| win.viewport)
            .expect("top scroll pill viewport")
            .rect;

        assert_eq!(app.state().app_focus, AppFocus::Prompt);
        assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: pill_rect.y,
            column: pill_rect.x.saturating_add(1),
            modifiers: KeyModifiers::empty(),
        })));

        app.render_silent();
        assert_eq!(app.state().app_focus, AppFocus::Prompt);
        assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));
        assert_eq!(
            app.transcript_window().document_view_state().cursor,
            cursor_before
        );
        let viewport_lines = transcript_viewport_lines(&app);
        let target_screen_row = viewport_lines
            .iter()
            .position(|line| line.contains(&label_before))
            .unwrap_or_else(|| {
                panic!(
                    "click {click} should reveal its user message: label={label_before:?}, lines={viewport_lines:?}"
                )
            });
        assert_eq!(
            target_screen_row, 2,
            "click {click} should clear the top pill and panel padding: {viewport_lines:?}"
        );
        let label_after = top_scroll_pill_label(&app).expect("top scroll pill label after click");
        assert_ne!(
            label_after, label_before,
            "click {click} should advance to the previous user message"
        );
    }
}

#[test]
fn wheel_follows_cadence_and_returns_to_precision() {
    use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = row_document_transcript_app(200, false);
    for (gap, expected) in [
        (0, 8),
        (5, 8),
        (8, 10),
        (80, 8),
        (65, 11),
        (50, 14),
        (20, 20),
    ] {
        let top = app.transcript_window().scroll_top;
        app.feed_one(SourceEvent::Tick(150));
        for _ in 0..8 {
            app.mouse(ScrollUp, (10, 5));
            app.feed_one(SourceEvent::Tick(gap));
        }
        assert_eq!(
            top - app.transcript_window().scroll_top,
            expected,
            "gap {gap}ms"
        );
    }
    let top = app.transcript_window().scroll_top;
    app.mouse(ScrollDown, (10, 5));
    assert_eq!(app.transcript_window().scroll_top, top + 1);
    for gap in [20, 20, 20, 90] {
        app.feed_one(SourceEvent::Tick(gap));
        app.mouse(ScrollDown, (10, 5));
    }
    assert_eq!(app.transcript_window().scroll_top, top + 9);
}

#[test]
fn wheel_bounds_are_validated_and_take_effect_live() {
    use crossterm::event::MouseEventKind::ScrollUp;
    let mut app = row_document_transcript_app(100, false);
    app.exec_lua_entry(
        r#"
        smelt.settings.wheel = { lines = 2, max_lines = 4 }
        local wheel = smelt.settings.wheel
        assert(not pcall(function() wheel.lines = 0 end))
        assert(not pcall(function() wheel.max_lines = 1 end))
        assert(not pcall(function() wheel.smooth_ms = -1 end))
        assert(wheel.lines == 2 and wheel.max_lines == 4)
    "#,
    )
    .unwrap();
    let top = app.transcript_window().scroll_top;
    for offset in [2, 5, 8, 12] {
        app.mouse(ScrollUp, (10, 5));
        assert_eq!(app.transcript_window().scroll_top, top - offset);
        app.feed_one(SourceEvent::Tick(20));
    }
    app.exec_lua_entry("smelt.settings.wheel.max_lines = 2")
        .unwrap();
    app.mouse(ScrollUp, (10, 5));
    assert_eq!(app.transcript_window().scroll_top, top - 14);
}

#[test]
fn smooth_wheel_moves_immediately_and_settles_without_drift() {
    use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = row_document_transcript_app(100, false);
    app.exec_lua_entry("smelt.settings.wheel = { lines = 5, smooth_ms = 80 }")
        .unwrap();
    let top = app.transcript_window().scroll_top;
    app.mouse(ScrollUp, (10, 5));
    assert_eq!(app.transcript_window().scroll_top, top - 1);
    for offset in [3, 5] {
        assert_eq!(
            app.tui.scroll.next_delay(app.tui.core.clock.instant_now()),
            Some(std::time::Duration::from_millis(20))
        );
        app.feed_one(SourceEvent::Tick(40));
        app.render_silent();
        assert_eq!(app.transcript_window().scroll_top, top - offset);
    }
    assert!(app
        .tui
        .scroll
        .next_delay(app.tui.core.clock.instant_now())
        .is_none());
    app.mouse(ScrollUp, (10, 5));
    app.mouse(ScrollDown, (10, 5));
    app.feed_one(SourceEvent::Tick(100));
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top, top - 1);
}

#[test]
fn wheel_burst_retargets_without_flushing_pending_rows() {
    use crossterm::event::MouseEventKind::ScrollUp;
    let mut app = row_document_transcript_app(100, false);
    app.exec_lua_entry("smelt.settings.wheel = { lines = 5, smooth_ms = 80 }")
        .unwrap();
    let top = app.transcript_window().scroll_top;
    app.mouse(ScrollUp, (10, 5));
    app.mouse(ScrollUp, (10, 5));
    assert_eq!(app.transcript_window().scroll_top, top - 2);
    app.feed_one(SourceEvent::Tick(80));
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top, top - 10);
}

#[test]
fn lua_scroll_by_uses_visual_rows_and_yields_to_absolute_navigation() {
    let mut app = row_document_transcript_app(100, false);
    let top = app.transcript_window().scroll_top;
    app.exec_lua_entry("local win = smelt.transcript.win; assert(win:scroll_by(-7) == win)")
        .unwrap();
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top, top - 7);
    app.exec_lua_entry("smelt.transcript.win:scroll_by(-9, { duration_ms = 80 })")
        .unwrap();
    app.feed_one(SourceEvent::Tick(40));
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top, top - 12);
    app.exec_lua_entry("smelt.transcript.win:set_scroll('tail')")
        .unwrap();
    app.feed_one(SourceEvent::Tick(80));
    app.render_silent();
    assert!(app.transcript_window().following_tail);
}

#[test]
fn wheel_scroll_in_visual_mode_preserves_cursor_screen_row() {
    let mut app = row_document_transcript_app(100, true);

    // Move cursor to row 5.
    app.type_char('5');
    app.type_char('G');
    let row_before = transcript_row_cursor_row(&app);
    assert_eq!(row_before, 4);

    // Enter visual mode.
    app.type_char('v');

    app.fixed_wheel(3);
    use crossterm::event::{MouseEvent, MouseEventKind};
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        row: 5,
        column: 10,
        modifiers: crossterm::event::KeyModifiers::empty(),
    })));
    app.render_silent();

    let row_after = transcript_row_cursor_row(&app);
    assert_eq!(
        row_after,
        row_before + 3,
        "cursor should follow viewport in visual mode"
    );
}

#[test]
fn mouse_drag_clears_visual_line_mode() {
    let mut app = row_document_transcript_app(100, true);

    // Enter visual-line mode.
    app.type_char('V');
    assert!(
        matches!(app.transcript_window().vim_mode, VimMode::VisualLine),
        "should start in visual-line mode"
    );

    // Start a mouse drag on the transcript.
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: 5,
        column: 10,
        modifiers: crossterm::event::KeyModifiers::empty(),
    })));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        row: 6,
        column: 10,
        modifiers: crossterm::event::KeyModifiers::empty(),
    })));

    // Visual-line mode should have been exited by the drag.
    assert!(
        matches!(app.transcript_window().vim_mode, VimMode::Normal),
        "mouse drag should exit visual-line mode, got {:?}",
        app.transcript_window().vim_mode
    );
}

#[test]
fn transcript_shift_selection_copy_copies_document_range() {
    let mut app = row_document_transcript_app(80, false);

    app.press_mod(KeyCode::Up, KeyModifiers::SUPER);
    for _ in 0..30 {
        app.press_mod(KeyCode::Down, KeyModifiers::SHIFT);
    }
    app.press_mod(KeyCode::Char('c'), KeyModifiers::SUPER);

    let yank = app.core_probe().clipboard.kill_ring.current().text();
    assert!(yank.contains("row 000 alpha beta"), "yank was {yank:?}");
    assert!(yank.contains("row 014 alpha beta"), "yank was {yank:?}");
}

#[test]
fn transcript_triple_click_event_pipeline_yanks_clicked_display_line() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    let expected = "Bestellung 10500 besta\u{308}tigt.pdf 日本 👩\u{200d}💻 🇨🇦";
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("```text\nalpha\nbeta\ngamma\n```\n\n{expected}").into(),
    });
    app.render_silent();

    let transcript_win = app.transcript_window();
    let vp = transcript_win
        .viewport
        .expect("transcript viewport after render");
    let pad_left = transcript_win.gutter_pad_left;
    let scroll_top = transcript_win.scroll_top() as usize;
    let buf = app
        .ui_probe()
        .buf(transcript_win.buf)
        .expect("transcript buffer");
    let line_idx = buf
        .lines()
        .iter()
        .position(|line| line.contains("Bestellung 10500"))
        .expect("target line rendered");
    assert!(line_idx >= scroll_top, "target line should be visible");
    let row = vp.rect.y + (line_idx - scroll_top) as u16;
    let column = vp
        .rect
        .x
        .saturating_add(vp.gutter_width)
        .saturating_add(pad_left)
        .saturating_add(3);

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
        expected
    );
}

/// Screen cell of byte `byte_offset` into the first rendered `needle` in
/// the transcript.
fn transcript_cell_of(app: &TestApp, needle: &str, byte_offset: usize) -> (u16, u16) {
    let win = app.transcript_window();
    let vp = win.viewport.expect("transcript viewport after render");
    let local_scroll = win.local_row(win.scroll_top()) as usize;
    let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
    let (line_idx, byte_col) = buf
        .lines()
        .iter()
        .enumerate()
        .find_map(|(idx, line)| line.find(needle).map(|col| (idx, col)))
        .unwrap_or_else(|| panic!("{needle:?} rendered in {:?}", buf.lines()));
    let line = buf.get_line(line_idx).expect("line");
    let cell = smelt_buffer::text::byte_to_cell(line, byte_col + byte_offset) as u16;
    let row = vp.rect.y + (line_idx - local_scroll) as u16;
    let column = vp.rect.x + vp.gutter_width + win.gutter_pad_left + cell;
    (row, column)
}

/// Double-clicks `(row, column)`, then drags the second press to `drag_to`
/// before releasing, as a pointer that jitters or moves on does.
fn double_click_and_drag(app: &mut TestApp, (row, column): (u16, u16), drag_to: (u16, u16)) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let send = |app: &mut TestApp, kind, (row, column): (u16, u16)| {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row,
            column,
            modifiers: KeyModifiers::empty(),
        })));
        app.render_silent();
    };
    send(app, MouseEventKind::Down(MouseButton::Left), (row, column));
    send(app, MouseEventKind::Up(MouseButton::Left), (row, column));
    send(app, MouseEventKind::Down(MouseButton::Left), (row, column));
    send(app, MouseEventKind::Drag(MouseButton::Left), drag_to);
    send(app, MouseEventKind::Up(MouseButton::Left), drag_to);
}

fn running_tool_output_app() -> TestApp {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 30);
    app.start_turn(1);
    let invocation_id = app.tool_started(
        "shell",
        "bash",
        std::collections::HashMap::from([("command".into(), serde_json::json!("cargo test"))]),
    );
    for line in 0..4 {
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            protocol::TurnEvent::ToolOutput {
                invocation_id,
                call_id: "shell".into(),
                line: format!("output line {line} with several words"),
            },
        )));
    }
    app.render_silent();
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);
    app
}

#[test]
fn transcript_double_click_keeps_word_when_pointer_jitters() {
    let mut app = running_tool_output_app();
    let cell = transcript_cell_of(&app, "several", 2);

    double_click_and_drag(&mut app, cell, cell);

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "several"
    );
}

#[test]
fn transcript_double_click_drag_extends_by_whole_words() {
    let mut app = running_tool_output_app();
    let cell = transcript_cell_of(&app, "several", 2);
    let forward = transcript_cell_of(&app, "words", 1);
    let backward = transcript_cell_of(&app, "with several", 1);

    double_click_and_drag(&mut app, cell, forward);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "several words"
    );

    app.clock.advance(std::time::Duration::from_secs(1));
    double_click_and_drag(&mut app, cell, backward);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "with several"
    );
}

/// The compaction preview is never saved, so no record holds it. Rows
/// measured above it while it streams must still leave the selection on it.
#[test]
fn transcript_double_click_keeps_word_on_streaming_compaction_preview() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    for index in 0..40 {
        app.push_user_block(&format!("transcript row {index}: {}", "content ".repeat(8)));
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("assistant row {index}: {}", "response ".repeat(8)).into(),
        });
    }
    app.set_context_token_baseline_for_harness(Some(500));
    app.follow_transcript_tail();
    app.render_silent();
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    let stream = |app: &mut TestApp, delta: &str| {
        app.dispatch_engine_event(EngineEvent::EngineAskDelta {
            id,
            delta: delta.into(),
        });
        app.render_silent();
    };
    stream(&mut app, "summary line 1");
    let cell = transcript_cell_of(&app, "compacting", 3);

    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), cell);
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), cell);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), cell);
    stream(&mut app, "\nsummary line 2");
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), cell);

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "compacting"
    );
}

#[test]
fn decorative_copy_owner_does_not_exclude_adjacent_content() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(44, 18);
    assert!(app.run_lua(
        r#"
        smelt.extend("transcript.root", "test.replace", function(_, block)
          local l = smelt.layout
          return l.hbox({
            { l.line({ { text = "icon", selectable = false } }), cols = 5 },
            l.line("Keep this selectable message.")
          })
        end)
    "#
    ));
    app.push_user_block("source");
    app.render_silent();
    drag_transcript_text(&mut app, "Keep", "message.");
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "Keep this selectable message."
    );
}

#[test]
fn user_timestamp_is_excluded_from_drag_copy_without_changing_wrapping() {
    let mut app = TestApp::builder()
        .with_vim(false)
        .with_wall_time(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_742_567_823))
        .build();
    app.set_terminal_size(44, 18);
    let message = "Preserve Unicode 語界 and long lines that wrap across the panel.\n\nKeep hard newlines at the end.";
    app.push_user_block(message);
    app.render_silent();

    let selected_rows = drag_transcript_text(&mut app, "14:37:03", "end.");
    assert!(selected_rows.count() >= 4);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        message
    );
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some(message)
    );
}

#[test]
fn transcript_drag_copy_preserves_bash_command_hard_newlines_only() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(52, 16);
    assert!(app.run_lua("smelt.settings.transcript = { view = { tools = { bash = 'expanded' } } }"));
    app.start_turn(42);
    let command = "printf 'first-logical-line alpha beta gamma delta epsilon zeta eta theta'\nprintf 'second-logical-line iota kappa lambda mu nu xi omicron pi'";
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(1),
            call_id: "wrapped-bash-copy".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([("command".into(), serde_json::json!(command))]),
            called_at_ms: 0,
        },
    )));
    app.render_silent();

    let selected_rows = drag_transcript_text(&mut app, "printf", "pi'");
    assert!(
        selected_rows.clone().count() >= 3,
        "command must span at least three visual rows"
    );
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some(command)
    );
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        command
    );
}

#[test]
fn transcript_triple_click_wrapped_markdown_highlights_and_copies_paragraph() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(52, 16);
    for i in 0..40 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("filler row {i:02}").into(),
        });
    }
    let expected = "This paragraph includes **markdown** and a curly ’ quote before beta so selection copy keeps beta aligned across wraps and highlights every soft-wrapped row in the paragraph.";
    app
        .push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: "This paragraph includes **markdown** and a curly ’ quote before beta so selection copy keeps beta aligned across wraps and highlights every soft-wrapped row in the paragraph.".into(),
        });
    for i in 0..20 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("trailing row {i:02}").into(),
        });
    }
    app.render_silent();
    pin_transcript_top_to_line_containing(&mut app, "curly");
    assert!(
        app.transcript_window().has_materialized_rows(),
        "regression should exercise row-backed transcript selection"
    );

    let (row, column) = {
        let win = app.transcript_window();
        let vp = win.viewport.expect("transcript viewport");
        let materialized = win.materialized_rows().expect("row-backed transcript");
        let scroll_top = win.scroll_top();
        let pad_left = win.gutter_pad_left;
        let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
        let local_scroll = win.local_row(scroll_top) as usize;
        let visible_end = local_scroll
            .saturating_add(vp.rect.height as usize)
            .min(buf.line_count());
        let line_idx = (local_scroll..visible_end)
            .find(|&idx| buf.lines()[idx].contains("curly"))
            .expect("wrapped markdown row visible");
        let abs_row = materialized.absolute_row(line_idx as crate::smelt_edit::RowIndex);
        let line = &buf.lines()[line_idx];
        let hit_col = smelt_buffer::text::byte_to_cell(line, line.find("curly").unwrap()) as u16;
        (
            vp.rect.y + abs_row.saturating_sub(scroll_top) as u16,
            vp.rect
                .x
                .saturating_add(vp.gutter_width)
                .saturating_add(pad_left)
                .saturating_add(hit_col),
        )
    };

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

    let copied = app.core_probe().clipboard.kill_ring.current().text();
    assert_eq!(copied, expected);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some(expected)
    );
    assert!(
        copied.contains("quote before beta"),
        "multibyte quote must not shift copied text: {copied:?}"
    );

    let (scroll_top, viewport_rows, highlighted_lines, highlights) = {
        let (buf_id, scroll_top, viewport_rows) = {
            let win = app.transcript_window();
            (win.buf, win.scroll_top(), win.viewport.unwrap().rect.height)
        };
        let highlights = app.transcript_selection_highlights(scroll_top, 0, viewport_rows);
        let buf = app.ui_probe().buf(buf_id).expect("transcript buffer");
        let lines = highlights
            .iter()
            .filter_map(|(line, _, _)| buf.get_line(*line))
            .filter(|line| {
                line.contains("paragraph") || line.contains("curly") || line.contains("beta")
            })
            .count();
        (scroll_top, viewport_rows, lines, highlights)
    };
    assert!(
        highlighted_lines >= 2,
        "yank flash should cover multiple wrapped rows at scroll_top={scroll_top}, viewport_rows={viewport_rows}; highlights={highlights:?}"
    );
}

#[test]
fn user_message_padding_click_snaps_cursor_after_left_pad() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(true).build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "hello".into(),
        image_labels: vec![],
        command: false,
        sent_at_ms: None,
    });
    app.render_silent();

    let transcript_win = app.transcript_window();
    assert!(
        !transcript_win.has_materialized_rows(),
        "single user message should exercise the byte-backed path"
    );
    let vp = transcript_win
        .viewport
        .expect("transcript viewport after render");
    let column = vp
        .rect
        .x
        .saturating_add(vp.gutter_width)
        .saturating_add(transcript_win.gutter_pad_left);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: vp.rect.y,
        column,
        modifiers: KeyModifiers::empty(),
    })));

    let win = app.transcript_window();
    let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
    assert_eq!(
        buf.display_cursor_pos(win.effective_endpoint()),
        (0, 1),
        "cursor should snap after the user-message left padding cell"
    );
}

#[test]
fn user_message_drag_to_line_end_does_not_select_bottom_padding_row() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(true).build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "hello".into(),
        image_labels: vec![],
        command: false,
        sent_at_ms: None,
    });
    app.render_silent();

    let transcript_win = app.transcript_window();
    assert!(
        !transcript_win.has_materialized_rows(),
        "single user message should exercise the byte-backed path"
    );
    let vp = transcript_win
        .viewport
        .expect("transcript viewport after render");
    let pad_left = transcript_win.gutter_pad_left;
    let buf = app
        .ui_probe()
        .buf(transcript_win.buf)
        .expect("transcript buffer");
    let text_row = buf
        .lines()
        .iter()
        .position(|line| line.contains("hello"))
        .expect("rendered user text row");
    let text_col = smelt_buffer::text::byte_to_cell(
        &buf.lines()[text_row],
        buf.lines()[text_row].find("hello").unwrap(),
    ) as u16;
    let row = vp.rect.y + text_row as u16;
    let column = vp
        .rect
        .x
        .saturating_add(vp.gutter_width)
        .saturating_add(pad_left)
        .saturating_add(text_col);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row,
        column,
        modifiers: KeyModifiers::empty(),
    })));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        row,
        column: column + "hello".len() as u16,
        modifiers: KeyModifiers::empty(),
    })));
    app.render_silent();

    let scroll_top = app.transcript_window().scroll_top;
    let highlights = app.transcript_selection_highlights(scroll_top, 0, vp.rect.height);
    assert!(
        highlights.iter().any(|(line, start, end)| {
            *line == text_row && *start == text_col && *end == text_col + "hello".len() as u16
        }),
        "text row should be highlighted, got {highlights:?}"
    );
    assert!(
            !highlights.iter().any(|(line, _, _)| *line > text_row),
            "selection ending after the last character must not include bottom padding, got {highlights:?}"
        );
}

#[test]
fn transcript_click_drag_in_vim_survives_multiple_drag_events() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().with_vim(true).build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "hello world".into(),
    });
    app.render_silent();

    let transcript_win = app.transcript_window();
    assert!(
        !transcript_win.has_materialized_rows(),
        "fresh/small transcript should exercise the byte-backed path"
    );
    let vp = transcript_win
        .viewport
        .expect("transcript viewport after render");
    let pad_left = transcript_win.gutter_pad_left;
    let row = vp.rect.y;
    let column = vp
        .rect
        .x
        .saturating_add(vp.gutter_width)
        .saturating_add(pad_left);

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row,
        column,
        modifiers: KeyModifiers::empty(),
    })));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        row,
        column: column + 2,
        modifiers: KeyModifiers::empty(),
    })));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        row,
        column: column + 4,
        modifiers: KeyModifiers::empty(),
    })));
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        row,
        column: column + 4,
        modifiers: KeyModifiers::empty(),
    })));

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        "hello",
        "vim drag selection should stay active across every Drag event"
    );
}

fn flash_cells(app: &mut TestApp) -> usize {
    let flash_bg = app.ui_probe().theme().get("YankFlash").bg;
    assert!(
        flash_bg.is_some(),
        "theme should define a YankFlash background"
    );
    let frame = app.render_to_frame();
    frame
        .styles
        .iter()
        .flatten()
        .filter(|style| style.bg == flash_bg)
        .count()
}

fn assert_flash_paints_then_expires(app: &mut TestApp, what: &str) {
    assert!(flash_cells(app) > 0, "{what} should paint the yank flash");
    app.clock.advance(
        smelt_buffer::kill_ring::YANK_FLASH_DURATION + std::time::Duration::from_millis(1),
    );
    assert_eq!(flash_cells(app), 0, "{what} flash should expire");
}

#[test]
fn transcript_visual_line_yank_paints_flash() {
    let mut app = row_document_transcript_app(20, true);
    app.type_char('V');
    app.type_char('j');
    app.type_char('y');
    assert_flash_paints_then_expires(&mut app, "transcript linewise yank");
}

#[test]
fn prompt_vim_visual_yank_paints_flash() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("hello world");
    app.press(KeyCode::Esc);
    app.type_char('0');
    app.type_char('v');
    app.type_char('e');
    app.type_char('y');
    assert_flash_paints_then_expires(&mut app, "prompt visual yank");
}

#[test]
fn prompt_drag_selection_release_paints_flash() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().build();
    app.type_text("hello world");
    app.render_silent();
    let rect = app
        .ui_probe()
        .split_rect(crate::app::PROMPT_WIN)
        .expect("prompt rect after render");
    let mouse = |kind, column| {
        SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row: rect.y,
            column,
            modifiers: KeyModifiers::empty(),
        }))
    };
    let start = rect.x + 2;
    app.feed_one(mouse(MouseEventKind::Down(MouseButton::Left), start));
    app.feed_one(mouse(MouseEventKind::Drag(MouseButton::Left), start + 5));
    app.feed_one(mouse(MouseEventKind::Up(MouseButton::Left), start + 5));
    assert_flash_paints_then_expires(&mut app, "prompt mouse release");
}

fn send_pointer(
    app: &mut TestApp,
    kind: crossterm::event::MouseEventKind,
    (row, column): (u16, u16),
) {
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind,
            row,
            column,
            modifiers: KeyModifiers::empty(),
        },
    )));
    app.render_silent();
}

const NATO: &str = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";

#[test]
fn transcript_visual_selection_keeps_its_text_across_a_width_change() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(60, 20);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: NATO.into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    let kilo = transcript_cell_of(&app, "kilo", 0);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), kilo);
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), kilo);
    app.type_char('v');
    for _ in 0..5 {
        app.type_char('e');
    }

    app.set_terminal_size(34, 20);
    app.render_silent();
    app.type_char('y');

    let expected = "kilo lima mike november oscar";
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        expected
    );

    app.set_terminal_size(60, 20);
    app.render_silent();
    app.type_text("gggv");
    app.render_silent();
    assert_eq!(app.transcript_selection_copy().as_deref(), Some(expected));
}

#[test]
fn transcript_wheel_during_drag_moves_selection_end_to_text_under_pointer() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = row_document_transcript_app(100, false);
    let text_under = |app: &TestApp, (row, _): (u16, u16)| {
        let win = app.transcript_window();
        let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
        let vp = win.viewport.expect("transcript viewport");
        let local = win.local_row(win.scroll_top()) as usize + usize::from(row - vp.rect.y);
        buf.get_line(local).unwrap_or_default().trim().to_string()
    };
    let press = transcript_cell_of(&app, "row 098", 0);
    // A gap row between blocks: the wheel brings a block row under it.
    let pointer = (press.0 - 3, press.1);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), press);
    send_pointer(&mut app, MouseEventKind::Drag(MouseButton::Left), pointer);
    assert_eq!(text_under(&app, pointer), "");

    send_pointer(&mut app, MouseEventKind::ScrollUp, pointer);
    let under_pointer = text_under(&app, pointer);
    assert!(under_pointer.starts_with("row 09"), "{under_pointer:?}");
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), pointer);

    let copied = app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_string();
    assert!(
        copied.starts_with(&under_pointer) && !copied.contains("row 098"),
        "selection should run from {under_pointer:?} to the press, copied {copied:?}"
    );
}

#[test]
fn transcript_focus_loss_mid_drag_drops_the_selection() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = running_tool_output_app();
    let before = app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_string();
    let from = transcript_cell_of(&app, "several", 0);
    let to = transcript_cell_of(&app, "words", 2);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), from);
    send_pointer(&mut app, MouseEventKind::Drag(MouseButton::Left), to);
    assert!(app
        .transcript_window()
        .document_view
        .selection_anchor
        .is_some());

    app.feed_one(SourceEvent::Term(Event::FocusLost));
    app.render_silent();
    assert!(app
        .transcript_window()
        .document_view
        .selection_anchor
        .is_none());

    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), to);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        before
    );
    assert!(app
        .transcript_window()
        .document_view
        .selection_anchor
        .is_none());
}

#[test]
fn transcript_click_wheel_click_is_two_single_clicks() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = row_document_transcript_app(100, true);
    let before = app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_string();
    let cell = transcript_cell_of(&app, "row 095", 4);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), cell);
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), cell);
    // Two notches keep a block row, not a gap row, under the pointer.
    send_pointer(&mut app, MouseEventKind::ScrollUp, cell);
    send_pointer(&mut app, MouseEventKind::ScrollUp, cell);
    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), cell);
    send_pointer(&mut app, MouseEventKind::Up(MouseButton::Left), cell);

    assert_eq!(
        app.core_probe().clipboard.kill_ring.current().text(),
        before
    );
}

fn drafted_email_app(email: &str) -> TestApp {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(70, 30);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("Here is a draft:\n\n{email}\n\nLet me know.").into(),
    });
    app.render_silent();
    app
}

fn drag_cells(app: &mut TestApp, from: (u16, u16), to: (u16, u16)) -> String {
    use crossterm::event::{MouseButton, MouseEventKind};
    app.mouse(MouseEventKind::Down(MouseButton::Left), from);
    app.mouse(MouseEventKind::Drag(MouseButton::Left), to);
    app.mouse(MouseEventKind::Up(MouseButton::Left), to);
    app.clock.advance(std::time::Duration::from_secs(1));
    app.core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_owned()
}

#[test]
fn quoted_email_copies_without_quote_markers() {
    let mut app = drafted_email_app("> Hi Sam,\n>\n> Thanks, **see** you.\n>\n> Leo");
    let (_, first) = app.screen_position("Hi Sam").unwrap();
    let (_, last) = app.screen_position("Leo").unwrap();

    assert_eq!(
        drag_cells(&mut app, (0, first - 1), (69, last + 1)),
        "Hi Sam,\n\nThanks, **see** you.\n\nLeo"
    );
    assert_eq!(
        drag_cells(&mut app, (0, first - 2), (69, last + 2)),
        "Here is a draft:\n\n> Hi Sam,\n>\n> Thanks, **see** you.\n>\n> Leo\n\nLet me know."
    );
}

#[test]
fn code_block_copies_without_fences_when_drag_spills_into_blank_rows() {
    let mut app = drafted_email_app("```\nHi Sam,\n\nLeo\n```");
    let (_, first) = app.screen_position("Hi Sam").unwrap();
    let (_, last) = app.screen_position("Leo").unwrap();

    assert_eq!(
        drag_cells(&mut app, (0, first - 1), (0, last + 1)),
        "Hi Sam,\n\nLeo"
    );
    assert_eq!(
        drag_cells(&mut app, (0, first), (69, last + 2)),
        "```\nHi Sam,\n\nLeo\n```\n\nLet me know."
    );
}

/// Clicks the middle of `path` in every shape of markdown a reply puts it in.
/// A file icon leads the path and takes no part in the copy.
#[test]
fn clicks_on_a_path_with_a_file_icon_copy_what_they_highlight() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mouse_file.rs");
    std::fs::write(&file, "x").unwrap();
    let path = file.to_str().unwrap();

    for (markdown, line) in [
        ("`P`", "P"),
        ("**`P`**", "P"),
        ("`P` is new", "`P` is new"),
        ("- `P`", "- `P`"),
        ("- `P`: new", "- `P`: new"),
        ("# `P`", "P"),
        ("> `P`", "P"),
        ("> `P` is new", "`P` is new"),
        ("see `P` now", "see `P` now"),
    ] {
        let markdown = markdown.replace('P', path);
        let mut app = TestApp::builder().with_vim(false).build();
        app.run_lua_result("smelt.settings.file_icons = true")
            .unwrap();
        app.set_terminal_size(150, 30);
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("Before.\n\n{markdown}\n\nAfter.").into(),
        });
        app.render_silent();
        let icon_and_path = format!("\u{e68b} {path}");
        let cell = transcript_cell_of(&app, &icon_and_path, icon_and_path.len() / 2);
        let copied = |app: &TestApp| {
            let ring = &app.core_probe().clipboard.kill_ring;
            ring.current().text().to_owned()
        };

        double_click_and_drag(&mut app, cell, cell);
        assert_eq!(copied(&app), path, "double click on {markdown:?}");

        app.clock.advance(std::time::Duration::from_secs(1));
        for _ in 0..3 {
            app.mouse(
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                (cell.1, cell.0),
            );
            app.mouse(
                crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
                (cell.1, cell.0),
            );
        }
        assert_eq!(
            copied(&app),
            line.replace('P', path),
            "triple click on {markdown:?}"
        );
    }
}

/// Text blocks that fill the screen, then a running tool that shows the last
/// lines of its output.
fn text_above_running_tool_app() -> (TestApp, protocol::InvocationId) {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(80, 24);
    for index in 0..12 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("block{index} has words{index}").into(),
        });
    }
    app.start_turn(1);
    let tool = start_bash(&mut app, "first");
    for line in 0..8 {
        stream_line(&mut app, tool, &format!("output line{line} streams"));
    }
    app.follow_transcript_tail();
    app.render_silent();
    (app, tool)
}

fn start_bash(app: &mut TestApp, call_id: &str) -> protocol::InvocationId {
    app.tool_started(
        call_id,
        "bash",
        std::collections::HashMap::from([("command".into(), serde_json::json!("cargo test"))]),
    )
}

fn stream_line(app: &mut TestApp, invocation_id: protocol::InvocationId, line: &str) {
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        protocol::TurnEvent::ToolOutput {
            invocation_id,
            call_id: "first".into(),
            line: line.into(),
        },
    )));
    app.render_silent();
}

/// Double-clicks `word` while `change` happens before the release. Returns
/// the text copied and the text left highlighted.
fn double_click_during(
    app: &mut TestApp,
    word: &str,
    change: impl FnOnce(&mut TestApp),
) -> (String, Option<String>) {
    use crossterm::event::{MouseButton, MouseEventKind};

    let cell = app.screen_position(word).expect("word on screen");
    app.mouse(MouseEventKind::Down(MouseButton::Left), cell);
    app.mouse(MouseEventKind::Up(MouseButton::Left), cell);
    app.mouse(MouseEventKind::Down(MouseButton::Left), cell);
    change(app);
    app.render_silent();
    app.mouse(MouseEventKind::Up(MouseButton::Left), cell);

    let copied = app.core_probe().clipboard.kill_ring.current().text().into();
    let win = app.transcript_window();
    let highlighted = win.document_view.yank_flash.map(|flash| {
        let (start, end) = (flash.range.start, flash.range.end);
        assert_eq!(start.row, end.row);
        let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
        let row = buf.get_line(win.local_row(start.row) as usize);
        smelt_buffer::text::slice(row.expect("row"), start.byte_col..end.byte_col).into()
    });
    (copied, highlighted)
}

#[test]
fn double_click_keeps_its_word_while_a_second_tool_shrinks_the_transcript() {
    let (mut app, _) = text_above_running_tool_app();
    let row_before = app.screen_position("words10").unwrap().1;

    let (copied, highlighted) = double_click_during(&mut app, "words10", |app| {
        start_bash(app, "second");
    });

    let row_after = app.screen_position("words10").unwrap().1;
    assert_ne!(row_before, row_after, "the text moved under the pointer");
    assert_eq!(copied, "words10");
    assert_eq!(highlighted.as_deref(), Some("words10"));
}

#[test]
fn double_click_in_streaming_output_follows_its_word() {
    let (mut app, tool) = text_above_running_tool_app();

    let (copied, highlighted) = double_click_during(&mut app, "line6", |app| {
        stream_line(app, tool, "output next streams");
    });
    assert_eq!(copied, "line6");
    assert_eq!(highlighted.as_deref(), Some("line6"));

    app.clock.advance(std::time::Duration::from_secs(1));
    let (copied, highlighted) = double_click_during(&mut app, "line7", |app| {
        for line in 0..8 {
            stream_line(app, tool, &format!("output later{line} streams"));
        }
    });
    assert_eq!(copied, "line7");
    assert_eq!(highlighted, None, "its line left the output shown");
}

#[test]
fn press_on_the_top_row_scrolls_only_once_it_drags() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = row_document_transcript_app(100, false);
    let top = app.transcript_window().viewport.unwrap().rect.y;
    assert_eq!(top, 0, "the transcript starts on the first terminal row");

    send_pointer(&mut app, MouseEventKind::Down(MouseButton::Left), (top, 2));
    assert!(!app.tick_drag_autoscroll_with_transcript_intent());

    send_pointer(&mut app, MouseEventKind::Drag(MouseButton::Left), (top, 5));
    assert!(app.tick_drag_autoscroll_with_transcript_intent());
}
