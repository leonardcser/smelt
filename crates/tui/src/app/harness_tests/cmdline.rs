use super::*;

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
    assert_eq!(state.cmdline_text, "zzban");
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

    let leaf = app
        .overlays_probe()
        .picker_leaves()
        .into_iter()
        .next()
        .expect("cmdline completion picker opens");
    let lines = picker_buffer_lines(&app, leaf);
    assert!(lines.iter().any(|line| line.starts_with(' ')));
    assert!(
        lines.iter().any(|line| line.contains("test command")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|line| !line.starts_with('>')), "{lines:?}");

    app.render_silent();
    let picker_rect = app
        .ui_probe()
        .paint_rect(crate::smelt_edit::PaintId::from(leaf))
        .expect("picker rect");
    let cmdline = app.well_known_probe().cmdline.expect("cmdline win");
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
    app.push_cmdline_history(
        crate::app::cmdline_history::CommandHistoryKind::Command,
        "older-command".to_string(),
    );

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("zz");

    app.press(KeyCode::Up);
    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert_eq!(state.cmdline_text, "older-command");

    app.press(KeyCode::Down);
    let state = app.state();
    assert_eq!(state.cmdline_text, "zz");
}

#[test]
fn cmdline_up_down_select_completion_when_picker_is_open() {
    let mut app = TestApp::builder().with_vim(true).build();
    register_cmdline_test_commands(&mut app);
    app.push_cmdline_history(
        crate::app::cmdline_history::CommandHistoryKind::Command,
        "older-command".to_string(),
    );

    app.press(KeyCode::Esc);
    app.press(KeyCode::Char(':'));
    app.type_text("zz");
    app.press(KeyCode::Tab);
    assert_eq!(app.state().picker_count, 1);
    assert_eq!(app.state().cmdline_text, "zz");
    assert_eq!(cmdline_completion_selected(&app), Some(0));

    app.press(KeyCode::Up);
    assert_eq!(app.state().picker_count, 1);
    assert_eq!(app.state().cmdline_text, "zz");
    assert_eq!(cmdline_completion_selected(&app), Some(1));

    let selected_label = cmdline_completion_selected_label(&app).expect("selected label");
    app.press(KeyCode::Tab);
    let state = app.state();
    assert_eq!(state.picker_count, 0);
    assert_eq!(state.cmdline_text, selected_label);
}

fn cmdline_completion_selected(app: &TestApp) -> Option<usize> {
    app.overlays_probe().cmdline_completion_selected()
}

fn cmdline_completion_selected_label(app: &TestApp) -> Option<String> {
    app.overlays_probe().selected_cmdline_completion_label()
}

fn register_cmdline_test_commands(app: &mut TestApp) {
    assert!(app.run_lua(
        r#"
        smelt.cmd.register("zzbanana", function() end, { desc = "test command banana" })
        smelt.cmd.register("zzband", function() end, { desc = "test command band" })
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
