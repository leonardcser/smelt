use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

fn conversation() -> TestApp {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(true)
        .build();
    app.set_terminal_size(80, 24);
    for i in 0..20 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
            text: format!("user target {i:02}"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: if i == 19 {
                (0..50)
                    .map(|n| format!("assistant line {n}"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into()
            } else {
                format!("answer {i}").into()
            },
        });
    }
    app.render_silent();
    app.focus_transcript();
    app.type_char('G');
    assert!(app.run_lua("smelt.prompt.win:focus()"));
    app.render_silent();
    app
}

fn click(app: &mut TestApp, expression: &str) {
    let (x, y) = app
        .eval_lua::<(u16, u16)>(&format!("local r = {expression}:rect(); return r.x, r.y"))
        .unwrap();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })));
    }
    app.render_silent();
}

/// Whether the top and the bottom pill are on screen.
fn visible_pills(app: &mut TestApp) -> (bool, bool) {
    app.render_silent();
    let visible = |kind: &str| {
        app.ui_probe()
            .named_win(&format!("smelt.scroll_pills.{kind}.win"))
            .is_some()
    };
    (visible("top"), visible("bottom"))
}

#[test]
fn pills_leave_the_transcript_cursor_row_uncovered() {
    let mut app = conversation();
    assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 5)"));
    app.focus_transcript();
    for (key, pills) in [
        ('M', (true, true)),
        ('H', (false, true)),
        ('L', (true, false)),
    ] {
        app.type_char(key);
        assert_eq!(visible_pills(&mut app), pills, "after {key}");
    }

    app.focus_prompt();
    assert_eq!(visible_pills(&mut app), (true, true));
    app.focus_transcript();
    assert_eq!(visible_pills(&mut app), (true, false));
}

#[test]
fn pills_hide_when_there_is_nowhere_to_jump() {
    let mut app = conversation();
    assert_eq!(visible_pills(&mut app), (true, false));
    assert!(app.run_lua("smelt.transcript.win:set_scroll(0)"));
    assert_eq!(visible_pills(&mut app), (false, true));
}

#[test]
fn custom_bar_press_handlers_exist_only_while_enabled() {
    let mut app = TestApp::builder().build();
    app.render_silent();
    let callbacks = app.tui.lua.shared().callbacks.lock().unwrap().len();
    app.exec_lua_entry(
        r#"
      smelt.statusline:set_view(function()
        local ui = smelt.ui
        __press_win = smelt.win.new(smelt.buf.new(), { surface = 'inert', scrollbar = false })
        __press_paint = smelt.paint.new(function(s) s:put_str(0, 0, 'click') end)
        __leaf_presses, __bar_presses = 0, 0
        __press_win:on('press', function() __leaf_presses = __leaf_presses + 1 end)
        return ui.hbox({
          { ui.leaf(__press_win, { size = { 10, 1 } }) },
          { ui.leaf(__press_paint, { size = { 10, 1 } }) },
        })
      end)
    "#,
    )
    .expect("mount custom bar without bar-level press handlers");
    app.render_silent();
    assert_eq!(
        app.tui.lua.shared().callbacks.lock().unwrap().len(),
        callbacks + 2
    );
    assert!(app.run_lua("smelt.statusline:configure({ on_press = function() __bar_presses = __bar_presses + 1 end })"));
    app.render_silent();
    assert_eq!(
        app.tui.lua.shared().callbacks.lock().unwrap().len(),
        callbacks + 4
    );
    click(&mut app, "__press_win");
    click(&mut app, "__press_paint");
    assert_eq!(app.eval_lua::<u32>("return __bar_presses").unwrap(), 2);
    assert!(app.run_lua("smelt.statusline:configure({ on_press = false })"));
    app.render_silent();
    assert_eq!(
        app.tui.lua.shared().callbacks.lock().unwrap().len(),
        callbacks + 2
    );
    click(&mut app, "__press_win");
    assert_eq!(app.eval_lua::<u32>("return __leaf_presses").unwrap(), 2);
    assert_eq!(app.eval_lua::<u32>("return __bar_presses").unwrap(), 2);
    assert!(app.run_lua("smelt.statusline:set_view(nil)"));
    app.render_silent();
    assert_eq!(
        app.tui.lua.shared().callbacks.lock().unwrap().len(),
        callbacks
    );
}

#[test]
fn failed_pill_remount_preserves_active_presentation() {
    let mut app = conversation();
    assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 1)"));
    app.render_silent();
    let buffers = app.tui.ui.iter_bufs().count();
    let renderers = app.tui.lua.shared().win_renderers.lock().unwrap().len();
    app.exec_lua_entry(
        r#"
      local bar, ui = smelt.transcript.pills.bottom, smelt.ui
      local old = bar.win
      local factory = function()
        __candidate_pill = smelt.paint.new(function(s) s:put_str(0, 0, 'active candidate') end)
        return ui.leaf(__candidate_pill, { size = { 20, 1 } })
      end
      bar.host_opts.width = 'invalid'
      assert(not pcall(bar.set_view, bar, factory))
      assert(bar.win == old and old:buf() ~= nil and not __candidate_pill:invalidate())
      bar.host_opts.width = nil
      bar:set_view(factory)
      assert(old:buf() == nil and bar.win == nil)
      bar.host_opts.width = 'invalid'
      assert(not pcall(bar.set_view, bar, nil))
      assert(bar.view_factory == factory and bar.win == nil and __candidate_pill:invalidate())
      bar.host_opts.width = nil
    "#,
    )
    .expect("keep old presentation until replacement mount succeeds");
    assert_eq!(app.tui.ui.iter_bufs().count(), buffers);
    assert_eq!(
        app.tui.lua.shared().win_renderers.lock().unwrap().len(),
        renderers - 1
    );
    assert!(app.render_to_frame().text().contains("active candidate"));
    click(&mut app, "__candidate_pill");
    assert!(app.transcript_window().following_tail);
}

#[test]
fn ctrl_end_pins_transcript_tail_without_leaving_prompt() {
    let mut app = conversation();
    for leave_insert in [false, true] {
        if leave_insert {
            app.press(KeyCode::Esc);
        }
        assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 5)"));
        app.render_silent();
        assert!(!app.transcript_window().following_tail);

        app.press_mod(KeyCode::End, KeyModifiers::CONTROL);
        app.render_silent();
        assert!(app.transcript_window().following_tail);
        assert_eq!(app.tui.focused_pane(), Some(crate::app::AppFocus::Prompt));
    }
}

#[test]
fn custom_pill_subtrees_keep_navigation_and_release_owned_paints() {
    let mut app = conversation();
    app.exec_lua_entry(
        r#"
      local ui = smelt.ui
      __builds = 0
      smelt.transcript.pills.top:set_view(function(ctx)
        __builds = __builds + 1
        __top_paint = smelt.paint.new(function(s)
          local state = ctx.state
          s:put_str(0, 0, state and state.label or "")
        end)
        local buf = smelt.buf.new()
        buf:set_lines({ "previous message" })
        __top_button = smelt.win.new(buf, { surface = "inert", scrollbar = false })
        return ui.vbox({
          { height = 1, ui.leaf(__top_paint, { size = { 24, 1 } }) },
          { height = 1, ui.leaf(__top_button, { size = { 24, 1 } }) },
        })
      end)
      smelt.transcript.pills.bottom:set_view(function()
        __bottom_paint = smelt.paint.new(function(s) s:put_str(0, 0, "go to tail") end)
        return ui.leaf(__bottom_paint, { size = { 12, 1 } })
      end)
    "#,
    )
    .expect("customize pill views");
    let frame = app.render_to_frame();
    assert!(
        frame.text().contains("previous message"),
        "{}",
        frame.text()
    );
    let tail = app.transcript_window().scroll_top;
    click(&mut app, "__top_button");
    assert!(app.transcript_window().scroll_top < tail);
    assert!(app.render_to_frame().text().contains("go to tail"));
    click(&mut app, "__bottom_paint");
    assert!(app.transcript_window().following_tail);
    assert!(!app
        .eval_lua::<bool>("return __bottom_paint:invalidate()")
        .unwrap());

    assert!(app.run_lua(
        r#"
      __old = __top_paint
      smelt.transcript.pills.top:configure({ visible = false })
      assert(not __old:invalidate())
      smelt.transcript.pills.top:configure({ visible = true })
    "#
    ));
    let frame = app.render_to_frame();
    assert!(
        frame.text().contains("previous message"),
        "{}",
        frame.text()
    );
    assert!(app.eval_lua::<u32>("return __builds").unwrap() >= 2);
    app.set_terminal_size(36, 16);
    assert!(app.render_to_frame().text().contains("previous message"));
}

#[test]
fn growing_custom_pill_keeps_navigation_below_current_geometry() {
    let mut app = conversation();
    app.exec_lua_entry(
        r#"
      local ui = smelt.ui
      smelt.transcript.pills.top:set_view(function(ctx)
        __pill_sizer = ui.sizer(24, 1)
        __growing_pill = smelt.paint.new(function(s)
          s:put_str(0, 0, "previous message")
        end)
        return ui.leaf(__growing_pill, { size = __pill_sizer })
      end)
    "#,
    )
    .expect("mount growing pill");
    app.render_silent();
    assert!(app.run_lua("__pill_sizer:set_size(24, 3)"));
    app.render_silent();
    let (y, height) = app
        .eval_lua::<(usize, usize)>("local r = __growing_pill:rect(); return r.y, r.height")
        .unwrap();
    assert_eq!(height, 3);
    click(&mut app, "__growing_pill");
    let frame = app.render_to_frame();
    assert!(
        frame
            .rows
            .iter()
            .skip(y + height)
            .any(|row| row.contains("user target 19")),
        "{}",
        frame.text()
    );
}

#[test]
fn rejected_pill_mount_releases_owned_leaves() {
    let mut app = conversation();
    let buffers = app.tui.ui.iter_bufs().count();
    app.exec_lua_entry(r#"
      local ui = smelt.ui
      for _, stop in ipairs({ true, false }) do
        local ok, err = pcall(function()
          smelt.transcript.pills.top:set_view(function(ctx)
            __rejected_paint = smelt.paint.new(function() end)
            __rejected_window = smelt.win.new(smelt.buf.new(), { surface = "inert" })
            if stop then error("factory stopped") end
            local split = ui.split("horizontal")
            local node = split:layout(ui.leaf(__rejected_window), ui.leaf(__rejected_paint, { size = { 10, 1 } }))
            return ui.vbox({ { node }, { node } })
          end)
        end)
        assert(not ok, "invalid pill mount accepted")
        assert(tostring(err):find(stop and "factory stopped" or "split"), tostring(err))
        assert(not __rejected_paint:invalidate(), "rejected Paint leaked")
        assert(__rejected_window:buf() == nil, "rejected window leaked")
        smelt.transcript.pills.top:set_view(nil)
      end
    "#).expect("roll back rejected pill mount");
    assert!(app.paint_registry_probe().all_ids().next().is_none());
    assert_eq!(app.tui.ui.iter_bufs().count(), buffers);
}

#[test]
fn unchanged_pill_labels_do_not_rewrite_buffers_on_scroll() {
    let mut app = conversation();
    let scroll = "local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 1)";
    assert!(app.run_lua(scroll));
    app.render_silent();
    let ids = ["top", "bottom"].map(|kind| {
        app.ui_probe()
            .named_buf(&format!("smelt.scroll_pills.{kind}.buf"))
            .unwrap()
    });
    let ticks = ids.map(|id| app.tui.ui.buf(id).unwrap().changedtick());
    assert!(app.run_lua(scroll));
    app.render_silent();
    assert_eq!(
        ids.map(|id| app.tui.ui.buf(id).unwrap().changedtick()),
        ticks
    );
}

#[test]
fn fitted_pill_sources_settle_height_for_their_actual_width() {
    let mut app = conversation();
    app.exec_lua_entry(
        r#"
      local bar = smelt.transcript.pills.bottom
      bar:clear()
      bar:add('responsive', function(ctx)
        if ctx.width < 20 then
          return { { text = 'narrow', row = 1 }, { text = 'second', row = 2 } }
        end
        return { text = 'narrow' }
      end)
    "#,
    )
    .expect("install responsive fitted source");
    assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 1)"));
    let frame = app.render_to_frame();
    assert!(
        frame.text().contains("narrow") && frame.text().contains("second"),
        "{}",
        frame.text()
    );
    let size = app
        .eval_lua::<(u16, u16)>(
            "local r = smelt.transcript.pills.bottom.win:rect(); return r.width, r.height",
        )
        .unwrap();
    assert_eq!(size, (6, 2));
}

#[test]
fn pill_sources_receive_new_view_state_when_label_is_unchanged() {
    let mut app = conversation();
    app.exec_lua_entry(
        r#"
      smelt.transcript.pills.top:add('label', function(ctx)
        __source_revision = ctx.state.view.revision
        __source_label = ctx.state.label
        return { text = 'view revision ' .. __source_revision }
      end)
    "#,
    )
    .expect("replace label with state-dependent source");
    app.render_silent();
    let before = app.eval_lua::<u64>("return __source_revision").unwrap();
    let label = app.eval_lua::<String>("return __source_label").unwrap();
    assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 1)"));
    app.render_silent();
    assert_eq!(
        app.eval_lua::<String>("return __source_label").unwrap(),
        label
    );
    assert!(app.eval_lua::<u64>("return __source_revision").unwrap() > before);
}

#[test]
fn pill_label_style_and_visibility_are_independent() {
    let mut app = conversation();
    app.exec_lua_entry(
        r##"
      smelt.transcript.pills.top:add("label", function(ctx)
        return { text = "previous: " .. ctx.state.label }
      end)
      smelt.transcript.pills.top:configure({
        style = { fg = "#abcdef", bg = "#123456", underline = true },
      })
    "##,
    )
    .expect("configure top label");
    let frame = app.render_to_frame();
    let (y, row) = frame
        .rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.contains("previous: user target"))
        .unwrap_or_else(|| panic!("{}", frame.text()));
    let x = row.find("previous:").unwrap();
    assert!(frame.styles[y][x].underline);
    assert_eq!(
        frame.styles[y][x].fg,
        Some(smelt_core::style::Color::Rgb {
            r: 0xab,
            g: 0xcd,
            b: 0xef
        })
    );
    assert!(app.run_lua("smelt.transcript.pills.top:configure({ visible = false })"));
    assert!(!app.render_to_frame().text().contains("previous:"));
    assert!(app.run_lua("smelt.transcript.pills.top:reset(); smelt.transcript.pills.top:add('label', smelt.transcript.pills.top:builtin('label'))"));
    let restored = app.render_to_frame();
    assert!(!restored.text().contains("previous:"));
    assert!(
        restored.text().contains("user target 19"),
        "{}",
        restored.text()
    );
}

fn scrolled_up(vim: bool) -> TestApp {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(vim)
        .build();
    app.set_terminal_size(80, 24);
    app.push_user_block("write the parser");
    for i in 0..60 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("answer {i}").into(),
        });
    }
    app.render_silent();
    scroll_up(&mut app);
    app
}

fn scroll_up(app: &mut TestApp) {
    assert!(app.run_lua("local w = smelt.transcript.win; w:set_scroll(w:scroll().top - 5)"));
    app.render_silent();
    assert!(!app.transcript_window().following_tail);
}

/// Whether the bottom pill is up, and whether it offers Esc Esc.
fn pill(app: &mut TestApp) -> (bool, bool) {
    app.tick_signals();
    app.render_silent();
    let text = app.render_to_frame().text();
    (
        text.contains("↓ latest"),
        text.contains("↓ latest  esc esc"),
    )
}

fn end_chord_window(app: &mut TestApp) {
    app.feed_one(SourceEvent::Tick(501));
}

fn double_escape(app: &mut TestApp) {
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    drive_lua_tasks(app);
    app.render_silent();
    end_chord_window(app);
}

#[test]
fn double_escape_jumps_to_latest_before_cancelling() {
    for vim in [false, true] {
        let mut app = scrolled_up(vim);
        app.start_turn(1);
        app.type_text("draft");
        assert_eq!(pill(&mut app), (true, true));

        app.press(KeyCode::Esc);
        end_chord_window(&mut app);
        assert!(
            !app.transcript_window().following_tail,
            "a single Esc keeps the reading position"
        );

        if vim {
            app.press(KeyCode::Char('i'));
        }
        double_escape(&mut app);
        assert!(app.transcript_window().following_tail);
        assert!(app.agent_running());
        assert_eq!(app.state().prompt_text, "draft");
        assert_eq!(pill(&mut app), (false, false));
        if vim {
            assert_eq!(app.state().vim_mode, VimMode::Insert);
        }

        double_escape(&mut app);
        assert!(!app.agent_running(), "Esc Esc cancels once at the bottom");
    }
}

#[test]
fn double_escape_jumps_to_latest_before_rewinding() {
    for vim in [false, true] {
        let mut app = scrolled_up(vim);
        double_escape(&mut app);
        assert!(app.transcript_window().following_tail);
        assert!(app.state().active_modal.is_none());

        double_escape(&mut app);
        assert!(
            app.state().active_modal.is_some(),
            "Esc Esc rewinds once at the bottom"
        );
    }
}

#[test]
fn double_escape_jumps_from_the_transcript() {
    let mut app = scrolled_up(false);
    app.focus_transcript();
    let top = app.transcript_window().scroll_top;
    app.press(KeyCode::Esc);
    end_chord_window(&mut app);
    assert_eq!(app.tui.focused_pane(), Some(crate::app::AppFocus::Prompt));
    assert_eq!(app.transcript_window().scroll_top, top);

    app.focus_transcript();
    double_escape(&mut app);
    assert!(app.transcript_window().following_tail);
}

#[test]
fn escape_dismisses_a_notice_before_jumping_to_latest() {
    let mut app = scrolled_up(false);
    app.notify_error("boom".into());
    assert_eq!(pill(&mut app), (true, false));
    app.press(KeyCode::Esc);
    assert!(app.toast().is_none());
    assert_eq!(pill(&mut app), (true, true));
    double_escape(&mut app);
    assert!(app.transcript_window().following_tail);
}

#[test]
fn vim_double_escape_dismisses_a_notice_before_anything_else() {
    for (visual, mode) in [(false, VimMode::Insert), (true, VimMode::Normal)] {
        let mut app = scrolled_up(true);
        app.start_turn(1);
        app.type_text("draft");
        if visual {
            app.press(KeyCode::Esc);
            end_chord_window(&mut app);
            app.press(KeyCode::Char('v'));
        }
        app.push_queued_message("queued".into());
        app.notify_application_error_sticky("boom".into());

        double_escape(&mut app);
        assert!(app.toast().is_none());
        assert!(app.agent_running());
        assert!(!app.transcript_window().following_tail);
        let state = app.state();
        assert_eq!(state.queued_inputs, vec!["queued".to_string()]);
        assert_eq!(state.prompt_text, "draft");
        assert_eq!(state.vim_mode, mode);
    }
}

#[test]
fn escape_unqueues_only_at_the_latest_output() {
    for vim in [false, true] {
        let mut app = scrolled_up(vim);
        app.start_turn(1);
        app.push_queued_message("queued".into());
        assert_eq!(pill(&mut app), (true, true));

        app.press(KeyCode::Esc);
        end_chord_window(&mut app);
        assert!(!app.transcript_window().following_tail);
        assert_eq!(app.state().queued_inputs, vec!["queued".to_string()]);

        double_escape(&mut app);
        assert!(app.transcript_window().following_tail);
        assert_eq!(app.state().queued_inputs, vec!["queued".to_string()]);

        app.press(KeyCode::Esc);
        assert!(app.state().queued_inputs.is_empty());
        assert_eq!(app.state().prompt_text, "queued");
        assert!(app.agent_running());
    }
}
