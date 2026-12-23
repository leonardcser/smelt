use super::*;

#[test]
fn removing_command_line_releases_the_input_and_bindings_for_a_plugin() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);
    app.press(KeyCode::Esc);
    app.type_text(":zzban");
    app.press(KeyCode::Tab);
    assert_eq!(app.state().picker_count, 1);
    app.run_lua_result(
        r#"
        smelt.cmd.command_line:remove()
        smelt.keymap.set('n', ':', function()
            local input = smelt.input.new({prefix = 'run ', pad_left = 4})
            local overlay = smelt.overlay.new({
                layout = smelt.ui.leaf(input:win()), modal = true, border = false,
                anchor = 'dock_top', height = 1, width = '100%',
            })
            input:on('submit', function()
                local text = input:text()
                overlay:close()
                smelt.cmd.ex(text)
            end)
        end)
        smelt.cmd.register('replacetest', function() ran = true end)
    "#,
    )
    .unwrap();
    assert!(!app.state().cmdline_open);
    assert_eq!(app.state().picker_count, 0);
    app.type_char('/');
    assert!(!app.state().cmdline_open);
    app.type_text(":replacetest");
    let frame = app.render_to_frame().text();
    assert!(
        frame.lines().next().unwrap().contains("run replacetest"),
        "{frame}"
    );
    app.press(KeyCode::Enter);
    app.run_lua_result("assert(ran)").unwrap();
    assert!(app.state().focused_overlay.is_none());
}

#[test]
fn cmdline_completion_stays_hidden_until_tab() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    assert!(app.state().cmdline_open);
    assert_eq!(app.state().picker_count, 0);

    app.type_text("zzban");
    assert_eq!(app.state().picker_count, 0);

    app.press(KeyCode::Tab);
    let state = app.state();
    assert_eq!(state.picker_count, 1);
    assert!(["zzbanana", "zzband"].contains(&state.cmdline_text.as_str()));
    assert_eq!(cmdline_completion_selected(&app), Some(0));
}

#[test]
fn cmdline_tab_completes_single_match_without_list() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("zzbana");
    app.press(KeyCode::Tab);

    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert_eq!(state.cmdline_text, "zzbanana");
}

#[test]
fn cmdline_renders_and_edits_unicode_by_grapheme() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    let input = "e\u{301}👩\u{200d}💻9\u{fe0f}🇨🇦";

    app.type_text(input);
    assert_eq!(app.state().cmdline_text, input);
    let frame = app.render_to_frame().text();
    for grapheme in ["e\u{301}", "👩\u{200d}💻", "9\u{fe0f}", "🇨🇦"] {
        assert!(frame.contains(grapheme), "frame: {frame}");
    }

    app.press(KeyCode::Left);
    app.press(KeyCode::Backspace);
    app.press(KeyCode::Delete);

    assert_eq!(app.state().cmdline_text, "e\u{301}👩\u{200d}💻");
}

#[test]
fn cmdline_completion_renders_prompt_style_list_above_cmdline() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 10);
    register_cmdline_test_commands(&mut app);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("zz");
    app.press(KeyCode::Tab);

    app.render_silent();
    let leaf = completion_leaf(&app).expect("cmdline completion picker opens");
    let lines = picker_buffer_lines(&app, leaf);
    assert!(lines.iter().any(|line| line.starts_with(' ')));
    assert!(
        lines.iter().any(|line| line.contains("test command")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|line| !line.starts_with('>')), "{lines:?}");

    let picker_rect = app
        .ui_probe()
        .paint_rect(crate::smelt_edit::PaintId::from(leaf))
        .expect("picker rect");
    let cmdline = app
        .ui_probe()
        .named_win("smelt.command_line")
        .expect("cmdline win");
    let cmdline_rect = app
        .ui_probe()
        .paint_rect(crate::smelt_edit::PaintId::from(cmdline))
        .expect("cmdline rect");
    assert_eq!(picker_rect.y + picker_rect.height, cmdline_rect.y);
}

#[test]
fn cmdline_up_down_use_history_when_completion_closed() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);
    app.press(KeyCode::Esc);
    app.type_text(":zzband");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Char(':'));
    app.type_text("zz");

    app.press(KeyCode::Up);
    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert_eq!(state.cmdline_text, "zzband");

    app.press(KeyCode::Down);
    let state = app.state();
    assert_eq!(state.cmdline_text, "zz");
}

#[test]
fn cmdline_completion_cycles_through_matches_and_typed_text() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);
    app.press(KeyCode::Esc);
    app.type_text(":zzband");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Char(':'));
    app.type_text("zzban");
    app.press(KeyCode::Tab);
    assert_eq!(cmdline_completion_selected(&app), Some(0));
    let first = app.state().cmdline_text;

    app.press(KeyCode::Tab);
    assert_eq!(cmdline_completion_selected(&app), Some(1));
    let second = app.state().cmdline_text;
    assert_ne!(first, second);
    assert!(["zzbanana", "zzband"].contains(&second.as_str()));

    app.press_mod(KeyCode::Char('n'), KeyModifiers::CONTROL);
    assert_eq!(cmdline_completion_selected(&app), None);
    assert_eq!(app.state().cmdline_text, "zzban");

    app.press(KeyCode::Down);
    assert_eq!(app.state().cmdline_text, first);

    app.press(KeyCode::BackTab);
    assert_eq!(app.state().cmdline_text, "zzban");
    app.press(KeyCode::Up);
    assert_eq!(app.state().cmdline_text, second);
    assert_eq!(app.state().picker_count, 1);
}

#[test]
fn cmdline_completion_accepts_with_ctrl_y_and_reverts_with_ctrl_e() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("zzban");
    app.press(KeyCode::Tab);
    app.press_mod(KeyCode::Char('e'), KeyModifiers::CONTROL);
    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert_eq!(state.cmdline_text, "zzban");

    app.press(KeyCode::Tab);
    app.press(KeyCode::Tab);
    let shown = app.state().cmdline_text;
    app.press_mod(KeyCode::Char('y'), KeyModifiers::CONTROL);
    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert!(state.cmdline_open);
    assert_eq!(state.cmdline_text, shown);
}

fn completion_leaf(app: &TestApp) -> Option<WinId> {
    let ui = app.ui_probe();
    let overlay = ui.named_overlay("smelt.command_matches")?;
    ui.iter_wins()
        .find_map(|(id, _)| (ui.overlay_for_leaf(id) == Some(overlay)).then_some(id))
}

fn cmdline_completion_selected(app: &TestApp) -> Option<usize> {
    let win = app.ui_probe().win(completion_leaf(app)?)?;
    (!win.config().row_highlights.is_empty()).then(|| win.cursor_row() as usize)
}

fn register_cmdline_test_commands(app: &mut TestApp) {
    assert!(app.run_lua(
        r#"
        smelt.cmd.register("zzbanana", function() end, { description = "test command banana" })
        smelt.cmd.register("zzband", function() end, { description = "test command band" })
        smelt.cmd.register("zzhidden", function() end, { hidden = true })
        "#,
    ));
}

#[test]
fn cmdline_undoes_and_redoes_edits() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("set wrap");
    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    assert_eq!(app.state().cmdline_text, "set ");

    app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
    assert_eq!(app.state().cmdline_text, "set wrap");
    app.press_mod(
        KeyCode::Char('z'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    );
    assert_eq!(app.state().cmdline_text, "set ");
}
