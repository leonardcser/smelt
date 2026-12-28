use super::*;

fn open_test_picker(app: &mut TestApp, spec: &str) -> WinId {
    app.run_lua_result(&format!("choices = smelt.picker.new({{{spec}}})"))
        .unwrap();
    app.ui_probe()
        .iter_wins()
        .map(|(id, _)| id)
        .find(|&win| app.has_picker(win))
        .expect("picker leaf")
}

fn open_long_prompt_picker(app: &mut TestApp) -> WinId {
    app.run_lua_result("rows = {}; for i = 1, 40 do rows[i] = 'item ' .. i end")
        .unwrap();
    open_test_picker(app, "items = rows, placement = 'prompt_docked'")
}

#[test]
fn picker_open_focuses_overlay() {
    let mut app = TestApp::builder().build();
    let leaf = open_test_picker(&mut app, "items = {'one','two','three'}");
    let s = app.state();
    assert!(s.focused_overlay.is_some());
    assert_eq!(app.ui_probe().focus(), Some(leaf));
}

#[test]
fn prompt_picker_ctrl_c_dismisses_before_idle_quit() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            _G.prompt_picker_dismissed = false
            _G.prompt_picker_on_dismiss = 0
            smelt.spawn(function()
                local result = smelt.picker.new({
                    placement = "prompt_docked",
                    items = {
                        { label = "alpha" },
                        { label = "beta" },
                    },
                    on_dismiss = function()
                        _G.prompt_picker_on_dismiss = _G.prompt_picker_on_dismiss + 1
                    end,
                }):wait()
                _G.prompt_picker_dismissed = result == nil
            end)
        "#,
    ));
    app.drive_lua_tasks();
    assert!(app.has_pickers(), "prompt picker should open");

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.drive_lua_tasks();

    assert!(!app.quit_requested(), "first Ctrl-C should not quit");
    assert!(!app.has_pickers(), "first Ctrl-C should dismiss picker");
    assert!(app.run_lua(r#"assert(_G.prompt_picker_dismissed == true)"#));
    assert!(app.run_lua(r#"assert(_G.prompt_picker_on_dismiss == 1)"#));

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(
        app.quit_requested(),
        "second Ctrl-C after dismissal should quit"
    );
}

#[test]
fn cancelling_a_prompt_picker_restores_the_draft_with_attachments_and_cursor() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("ab");
    app.insert_attachment("draft.png".into());
    let before_last_word = app.prompt_source();
    app.type_text("cd");
    app.press(KeyCode::Left);
    let draft = app.prompt_source();
    app.run_lua_result(
        r#"
        smelt.spawn(function()
            smelt.picker.new({ placement = 'prompt_docked', items = {'abcd'} }):wait()
        end)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    assert!(app.has_pickers());
    app.type_text("filter");
    app.press(KeyCode::Esc);
    app.drive_lua_tasks();
    assert_eq!(app.prompt_source(), draft);
    assert_eq!(app.eval_lua::<i64>("return smelt.prompt.cursor()"), Ok(3));
    app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
    assert_eq!(app.prompt_source(), before_last_word);
    app.assert_invariants();
}

#[test]
fn plugin_draft_restore_is_one_shot_and_session_bound() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("draft");
    app.run_lua_result(
        r#"
        local restore = smelt.prompt.save_draft()
        smelt.prompt.set_text('query')
        assert(restore() and smelt.prompt.text() == 'draft')
        smelt.prompt.set_text('updated')
        assert(not restore() and smelt.prompt.text() == 'updated')
        _G.restore_previous = smelt.prompt.save_draft()
    "#,
    )
    .unwrap();
    app.reset_session();
    app.run_lua_result(
        r#"
        smelt.prompt.set_text('new session')
        assert(not restore_previous() and smelt.prompt.text() == 'new session')
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn prompt_picker_esc_fires_on_dismiss() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            _G.prompt_picker_esc_dismissed = false
            _G.prompt_picker_esc_on_dismiss = 0
            smelt.spawn(function()
                local result = smelt.picker.new({
                    placement = "prompt_docked",
                    items = {
                        { label = "alpha" },
                        { label = "beta" },
                    },
                    on_dismiss = function()
                        _G.prompt_picker_esc_on_dismiss = _G.prompt_picker_esc_on_dismiss + 1
                    end,
                }):wait()
                _G.prompt_picker_esc_dismissed = result == nil
            end)
        "#,
    ));
    app.drive_lua_tasks();
    assert!(app.has_pickers(), "prompt picker should open");

    app.press(KeyCode::Esc);
    app.drive_lua_tasks();

    assert!(!app.has_pickers(), "Esc should dismiss picker");
    assert!(app.run_lua(r#"assert(_G.prompt_picker_esc_dismissed == true)"#));
    assert!(app.run_lua(r#"assert(_G.prompt_picker_esc_on_dismiss == 1)"#));
}

#[test]
fn prompt_picker_keeps_current_check_visible_without_inserting_it() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(20, 12);
    app.run_lua_result(
        r#"
        smelt.picker.new({
            placement = "prompt_docked",
            items = { { label = "other" }, { label = "a long current model name", current = true } },
        })
        "#,
    )
    .unwrap();
    app.type_text("long");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("… ✓"), "{frame}");
    app.press(KeyCode::Tab);
    assert_eq!(app.state().prompt_text, "a long current model name");
}

#[test]
fn command_picker_ignores_leftover_prompt_text() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            smelt.cmd.register_picker("pick_test", {
                items = { { label = "alpha" }, { label = "beta" } },
                on_enter = function() end,
            })
            smelt.prompt.set_text("zzzz")
            smelt.spawn(function() smelt.cmd.run("pick_test") end)
        "#,
    ));
    app.drive_lua_tasks();
    assert!(app.has_pickers());
    assert!(app.run_lua(r#"assert(smelt.prompt.text() == "")"#));
}

#[test]
fn floating_picker_ctrl_c_dismisses_before_idle_quit() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            _G.floating_picker_dismissed = false
            _G.floating_picker_on_dismiss = 0
            smelt.spawn(function()
                local result = smelt.picker.new({
                    items = {
                        { label = "alpha" },
                        { label = "beta" },
                    },
                    placement = "center",
                    on_dismiss = function()
                        _G.floating_picker_on_dismiss = _G.floating_picker_on_dismiss + 1
                    end,
                }):wait()
                _G.floating_picker_dismissed = result == nil
            end)
        "#,
    ));
    app.drive_lua_tasks();
    assert!(app.has_pickers(), "floating picker should open");

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.drive_lua_tasks();

    assert!(!app.quit_requested(), "first Ctrl-C should not quit");
    assert!(!app.has_pickers(), "first Ctrl-C should dismiss picker");
    assert!(app.run_lua(r#"assert(_G.floating_picker_dismissed == true)"#));
    assert!(app.run_lua(r#"assert(_G.floating_picker_on_dismiss == 1)"#));

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(
        app.quit_requested(),
        "second Ctrl-C after dismissal should quit"
    );
}

#[test]
fn floating_picker_accepts_original_string_item_and_reports_selection() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            _G.floating_picker_selected = {}
            _G.floating_picker_result = nil
            smelt.spawn(function()
                _G.floating_picker_result = smelt.picker.new({
                    items = { "alpha", "beta" },
                    placement = "center",
                    on_select = function(item)
                        table.insert(_G.floating_picker_selected, item)
                    end,
                }):wait()
            end)
        "#,
    ));
    app.drive_lua_tasks();
    assert!(app.run_lua(r#"assert(_G.floating_picker_selected[1] == "alpha")"#));

    app.press(KeyCode::Down);
    app.drive_lua_tasks();
    assert!(app.run_lua(r#"assert(_G.floating_picker_selected[2] == "beta")"#));

    app.press(KeyCode::Enter);
    app.drive_lua_tasks();
    assert!(app.run_lua(
        r#"
            assert(_G.floating_picker_result.index == 2)
            assert(_G.floating_picker_result.item == "beta")
            assert(_G.floating_picker_result.action == "enter")
        "#,
    ));
}

#[test]
fn floating_picker_formats_a_bounded_slice_and_accepts_the_original_distant_item() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        calls = 0
        local items = setmetatable({}, {
            __len = function() return 1000000 end,
            __index = function(_, i) return { id = i } end,
        })
        choices = smelt.picker.new({
            items = items,
            render = function(item)
                calls = calls + 1
                return 'row ' .. item.id
            end,
        })
        choices:move(899999)
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("row 900000"), "{frame}");
    app.run_lua_result(
        r#"
        assert(calls < 300, calls)
        choices:submit()
        assert(choices:wait().item.id == 900000)
    "#,
    )
    .unwrap();
    assert!(!app.has_pickers());
}

#[test]
fn picker_open_renders_items_into_buffer() {
    let mut app = TestApp::builder().build();
    let leaf = open_test_picker(&mut app, "items = {'alpha','beta','gamma'}");
    app.render_silent();
    let lines = picker_buffer_lines(&app, leaf);
    assert_eq!(lines.len(), 3);
    assert!(lines[0].contains("alpha"));
    assert!(lines[1].contains("beta"));
    assert!(lines[2].contains("gamma"));
}

#[test]
fn picker_move_updates_cursor() {
    let mut app = TestApp::builder().build();
    let leaf = open_test_picker(&mut app, "items = {'a','b','c','d'}");
    let initial_cpos = app.ui_probe().win(leaf).map(|w| w.cpos()).unwrap_or(0);

    app.run_lua_result("choices:move(2); assert(choices:selected() == 'c')")
        .unwrap();
    let new_cpos = app.ui_probe().win(leaf).map(|w| w.cpos()).unwrap_or(0);
    assert_ne!(initial_cpos, new_cpos, "cursor moved with selection");
}

#[test]
fn prompt_picker_accepts_the_visible_cursor_after_external_navigation() {
    let mut app = TestApp::builder().build();
    open_long_prompt_picker(&mut app);
    app.render_silent();
    app.run_lua_result(
        r#"
        choices:win():set_cursor(2)
        assert(choices:selected() == 'item 39')
        choices:submit()
        local result = choices:wait()
        assert(result.index == 39 and result.item == 'item 39')
    "#,
    )
    .unwrap();
}

#[test]
fn picker_wheel_pans_viewport_when_unfocused() {
    let mut app = TestApp::builder().build();
    let leaf = open_long_prompt_picker(&mut app);
    app.render();
    assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));

    let leaf_rect = app
        .paint_rect(smelt_edit::PaintId::from(leaf))
        .expect("picker leaf has a rect after render");
    // Pick a cell inside the picker rect.
    let row = leaf_rect.y + 1;
    let col = leaf_rect.x + 1;

    let pre_scroll = app.ui_probe().win(leaf).unwrap().scroll_top();
    // The best match starts at the bottom, nearest the prompt.
    app.scroll_at(col, row, -3);
    let post_scroll = app.ui_probe().win(leaf).unwrap().scroll_top();
    assert!(
        post_scroll < pre_scroll,
        "wheel over unfocused picker must pan scroll_top (pre={pre_scroll}, post={post_scroll})",
    );
}

#[test]
fn a_scroll_over_a_closed_picker_does_not_go_on_in_the_transcript() {
    let mut app = super::transcript_scroll::long_transcript_app(100, 80, 24);
    app.fixed_wheel(3);
    let leaf = open_test_picker(&mut app, "items = {'a','b','c','d'}");
    app.render();
    let rect = app
        .paint_rect(smelt_edit::PaintId::from(leaf))
        .expect("picker leaf has a rect after render");
    let wheel = |app: &mut TestApp| {
        app.mouse(
            crossterm::event::MouseEventKind::ScrollUp,
            (rect.x + 1, rect.y + 1),
        );
        app.render();
        app.transcript_window().scroll_top()
    };
    let before = app.transcript_window().scroll_top();
    assert!(before > 0);
    assert_eq!(wheel(&mut app), before);
    app.press(KeyCode::Esc);
    assert!(app.ui_probe().win(leaf).is_none());
    app.render();
    let before = app.transcript_window().scroll_top();
    assert_eq!(wheel(&mut app), before);
    app.clock.advance(Duration::from_millis(300));
    assert!(wheel(&mut app) < before);
}

#[test]
fn picker_dismiss_releases_window() {
    let mut app = TestApp::builder().build();
    let leaf = open_test_picker(&mut app, "items = {'a','b'}");
    app.press(KeyCode::Esc);
    assert!(app.ui_probe().win(leaf).is_none());
    app.run_lua_result("assert(choices:win() == nil)").unwrap();
}

#[test]
fn prompt_picker_opens_a_page_then_searches_all_items() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        reads = 0
        local items = setmetatable({}, {
            __len = function() return 1000 end,
            __index = function(_, i)
                if i > 1000 then return end
                reads = reads + 1
                return i == 1000 and 'needle' or 'row ' .. i
            end,
        })
        choices = smelt.picker.new({ placement = 'prompt_docked', items = items })
        "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("row 1"));
    app.run_lua_result("assert(reads < 100, reads)").unwrap();
    app.type_text("ndl");
    assert!(app.render_to_frame().text().contains("needle"));
    app.press(KeyCode::Enter);
    app.run_lua_result("assert(choices:wait().index == 1000)")
        .unwrap();
}

#[test]
fn picker_filters_as_the_user_types() {
    let mut app = TestApp::builder().build();
    let leaf = open_test_picker(
        &mut app,
        "placement = 'prompt_docked', items = {'apple','apricot','banana','cherry'}",
    );
    assert_eq!(picker_buffer_lines(&app, leaf).len(), 4);
    app.type_text("ap");
    app.render_silent();
    assert_eq!(picker_buffer_lines(&app, leaf).len(), 2);
    app.type_char('p');
    app.render_silent();
    let lines = picker_buffer_lines(&app, leaf);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("apple"));
}

#[test]
fn prompt_docked_picker_clamps_height_to_headroom() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 6);

    let leaf = open_long_prompt_picker(&mut app);

    app.render();

    let picker_rect = app
        .paint_rect(smelt_edit::PaintId::from(leaf))
        .expect("picker has a rect");
    let prompt_rect = app
        .split_rect(crate::app::PROMPT_WIN)
        .expect("prompt has a rect");

    assert!(
        picker_rect.y + picker_rect.height <= prompt_rect.y,
        "picker at {picker_rect:?} overlaps prompt at {prompt_rect:?}"
    );

    // The picker should be clamped below its 8-row desired cap when the
    // terminal is short; the exact height depends on chrome, so the real
    // invariant is the non-overlap check above.
    assert!(
        picker_rect.height <= 8,
        "picker height {} should not exceed the requested cap",
        picker_rect.height
    );
}

#[test]
fn prompt_popups_follow_custom_chrome_instead_of_detached_bars() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        ui.source('screen', 'root', function()
            local input = ui.region('prompt', ui.frame(ui.leaf(smelt.prompt.win), { padding = 1 }))
            return ui.vbox({
                { ui.leaf(smelt.prompt.top.win), height = 1 },
                { ui.leaf(smelt.prompt.aux.win), height = 1 },
                { ui.leaf(smelt.transcript.win), height = 'fill' },
                { input, height = 3 },
            })
        end)
    "#,
    )
    .unwrap();
    app.render_silent();
    app.tui.notify("custom notice".into());
    let frame = app.render_to_frame().text();
    assert!(
        frame.lines().nth(20).unwrap().contains("custom notice"),
        "{frame}"
    );
    let leaf = open_test_picker(&mut app, "placement = 'prompt_docked', items = {'first'}");
    app.render_silent();
    let picker = app.paint_rect(leaf.into()).unwrap();
    assert_eq!(
        (picker.x, picker.width, picker.y + picker.height),
        (0, 80, 21)
    );
}

#[test]
fn prompt_docked_picker_relayouts_on_resize() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);

    let leaf = open_long_prompt_picker(&mut app);

    app.render();
    let tall_rect = app
        .paint_rect(smelt_edit::PaintId::from(leaf))
        .expect("picker has a rect");
    assert_eq!(tall_rect.height, 8);

    app.set_terminal_size(80, 6);
    app.render();
    let short_rect = app
        .paint_rect(smelt_edit::PaintId::from(leaf))
        .expect("picker has a rect");

    assert!(
        short_rect.height < tall_rect.height,
        "picker should shrink after resize: tall={tall_rect:?}, short={short_rect:?}"
    );
    let prompt_rect = app
        .split_rect(crate::app::PROMPT_WIN)
        .expect("prompt has a rect");
    assert!(
        short_rect.y + short_rect.height <= prompt_rect.y,
        "shrunk picker at {short_rect:?} overlaps prompt at {prompt_rect:?}"
    );
}

#[test]
fn theme_picker_previews_on_input_and_confirms_selection() {
    let mut app = TestApp::builder().build();
    app.run_lua_result("assert(smelt.theme.session().theme == nil)")
        .unwrap();

    app.type_text("/theme");
    app.press(KeyCode::Enter);
    app.drive_lua_tasks();
    assert!(app.has_pickers(), "theme picker should open");
    app.run_lua_result("assert(smelt.theme.session().theme == nil)")
        .unwrap();
    app.type_text("default");
    app.drive_lua_tasks();
    app.run_lua_result("assert(smelt.theme.session().theme == 'default')")
        .unwrap();

    app.press(KeyCode::Enter);
    app.drive_lua_tasks();

    assert!(app.lua_messages_contain("theme for this session:"));
    assert!(!app.lua_messages_contain("cmd.register_picker on_enter:"));
}

#[test]
fn color_default_previews_cancels_and_restores_custom_colors() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.theme.set("SmeltSlug", { fg = 210, reverse = true })
        smelt.theme.set("SmeltSeparator", { fg = 211, bg = 212, bold = true })
        function assert_color(bg, fg)
            local slug = smelt.theme.get("SmeltSlug")
            local separator = smelt.theme.get("SmeltSeparator")
            assert(slug.bg == bg and slug.fg == 210 and slug.reverse)
            assert(separator.fg == fg and separator.bg == 212 and separator.bold)
        end
        tint = smelt.theme.presets[1].ansi
        "#,
    )
    .unwrap();

    let open = |app: &mut TestApp| {
        app.type_text("/color");
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
        assert!(app.has_pickers());
    };
    open(&mut app);
    app.press(KeyCode::Up);
    app.drive_lua_tasks();
    app.run_lua_result("assert_color(tint, tint)").unwrap();
    app.press(KeyCode::Enter);
    app.drive_lua_tasks();
    app.run_lua_result("assert_color(tint, tint)").unwrap();

    let assert_marker_matches_label = |app: &mut TestApp| {
        app.render_silent();
        let (x, y) = app.screen_position("○ default").expect("default marker");
        let frame = app.tui.ui.flushed_snapshot();
        assert_eq!(
            frame.style_at(x, y).unwrap().fg,
            frame.style_at(x + 2, y).unwrap().fg,
            "the default marker should use the same foreground as its label"
        );
    };
    open(&mut app);
    app.run_lua_result("assert_color(tint, tint)").unwrap();
    assert_marker_matches_label(&mut app);
    app.press(KeyCode::Up);
    app.drive_lua_tasks();
    assert_marker_matches_label(&mut app);
    app.press(KeyCode::Down);
    app.drive_lua_tasks();
    app.run_lua_result("assert_color(nil, 211)").unwrap();
    app.press(KeyCode::Esc);
    app.drive_lua_tasks();
    app.run_lua_result("assert_color(tint, tint)").unwrap();

    open(&mut app);
    app.press(KeyCode::Enter);
    app.drive_lua_tasks();
    app.run_lua_result("assert_color(nil, 211)").unwrap();
}

#[test]
fn color_default_command_clears_only_the_session_tint() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.theme.set("SmeltSlug", { bg = 210 })
        smelt.theme.set("SmeltSeparator", { fg = 211 })
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let run = |app: &mut TestApp, command: &str| {
        app.type_text(command);
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
    };
    run(&mut app, "/color ember");
    run(&mut app, "/color mint");
    app.reload_lua();
    app.run_lua_result("assert(smelt.theme.get('SmeltSlug').bg == 115)")
        .unwrap();
    run(&mut app, "/color default");
    app.run_lua_result(
        r#"
        assert(smelt.theme.get("SmeltSlug").bg == 210)
        assert(smelt.theme.get("SmeltSeparator").fg == 211)
        "#,
    )
    .unwrap();

    app.run_lua_result(
        r#"
        smelt.theme.apply("catppuccin-mocha")
        function session_colors()
            return smelt.json.encode({
                bg = smelt.theme.get("SmeltSlug").bg,
                fg = smelt.theme.get("SmeltSeparator").fg,
            })
        end
        original = session_colors()
        "#,
    )
    .unwrap();
    run(&mut app, "/color ember");
    app.run_lua_result(
        r#"
        smelt.theme.apply("catppuccin-mocha")
        assert(smelt.theme.get("SmeltSlug").bg == 208)
        assert(smelt.theme.get("SmeltSeparator").fg == 208)
        "#,
    )
    .unwrap();
    run(&mut app, "/color default");
    app.run_lua_result("assert(session_colors() == original)")
        .unwrap();
}

#[test]
fn prompt_picker_polls_until_ready_and_stops_on_close() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local timer, reads
        local every = smelt.timer.every
        smelt.timer.every = function(_, tick)
            assert(not timer)
            timer = tick
            return smelt.reg.new(function() timer = nil end)
        end
        local function open()
            reads = 0
            return smelt.picker.new({
                loading_delay_ms = 100, loading_poll_ms = 50,
                provider = function()
                    reads = reads + 1
                    if reads == 4 then return { items = {'a', 'b'}, searching = true } end
                    if reads == 6 then return { items = {'b', 'a'} } end
                    return { items = {}, searching = true }
                end,
            })
        end
        local p = open()
        timer()
        assert(not p:win())
        timer()
        assert(p:win() and not p:selected())
        timer()
        p:move(1)
        assert(p:selected() == 'b')
        timer()
        assert(p:selected() == 'b')
        timer()
        assert(not timer and p:selected() == 'b')
        p:close()
        open():close()
        assert(not timer)
        smelt.timer.every = every
        "#,
    )
    .unwrap();
}

#[test]
fn prompt_picker_shows_rows_of_an_earlier_query_and_enter_waits_for_its_own() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.spawn(function()
            local result = smelt.picker.new({
                placement = 'prompt_docked',
                provider = function(query)
                    if query == '' then return { items = { 'alpha', 'beta' } } end
                    if arrived then return { items = { 'beta' } } end
                    return { items = { 'gamma', 'beta' }, searching = true, answers = 'b' }
                end,
            }):wait()
            chosen = result.item
        end)
        "#,
    )
    .unwrap();
    app.type_text("be");
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("gamma") && !frame.contains("alpha"),
        "{frame}"
    );
    app.press(KeyCode::Enter);
    app.run_lua_result(
        r#"
        assert(chosen == nil)
        arrived = true
        smelt.signal.set('search_answers', smelt.signal.get('search_answers') + 1)
        "#,
    )
    .unwrap();
    app.settle_lua();
    app.run_lua_result("assert(chosen == 'beta', chosen)")
        .unwrap();
}

#[test]
fn prompt_picker_keeps_the_best_match_nearest_a_moving_input() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        at_top = ui.source('screen', 'root', function()
            return ui.vbox({
                { ui.leaf(smelt.prompt.win), height = 1 },
                { ui.leaf(smelt.transcript.win), height = 'fill' },
            })
        end)
        choices = smelt.picker.new({
            placement = 'prompt_docked', items = { 'alpha', 'beta', 'gamma' },
        })
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    assert!(frame.lines().nth(1).unwrap().contains("alpha"), "{frame}");
    app.press(KeyCode::Down);
    app.run_lua_result("assert(choices:selected() == 'beta'); at_top:remove()")
        .unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.find("beta").unwrap() < frame.find("alpha").unwrap(),
        "{frame}"
    );
    app.press(KeyCode::Up);
    app.run_lua_result("assert(choices:selected() == 'gamma'); choices:close()")
        .unwrap();
}

#[test]
fn prompt_picker_custom_rank_uses_returned_indices() {
    for key in [KeyCode::Enter, KeyCode::Tab] {
        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            local first = { label = 'first', payload = { value = 1 } }
            local second = { label = 'second', payload = { value = 2 } }
            smelt.spawn(function()
                local result = smelt.picker.new({
                    placement = 'prompt_docked', items = { first, second },
                    rank = function(items, query)
                        assert(items[1] == first and items[2] == second)
                        assert(items[2].payload.value == 2 and items[2]._idx == nil)
                        return query == '' and { 1, 2 } or { 2, false, 0, 99 }
                    end,
                    render = function(item) return 'custom ' .. item.payload.value end,
                }):wait()
                assert(result.item == second and result.index == 2)
                rank_accepted = true
            end)
        "#,
        )
        .unwrap();
        app.drive_lua_tasks();
        app.type_text("filter");
        assert!(app.render_to_frame().text().contains("custom 2"));
        app.press(key);
        app.drive_lua_tasks();
        app.run_lua_result("assert(rank_accepted)").unwrap();
    }
}
