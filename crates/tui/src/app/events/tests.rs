use crate::app::test_harness::{SourceEvent, TestApp};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use protocol::AgentMode;

#[test]
fn key_releases_are_ignored_without_disabling_key_repeat() {
    let mut app = TestApp::builder().build();
    for kind in [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ] {
        app.tui
            .dispatch_terminal_event(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                kind,
            )));
    }

    assert_eq!(app.state().prompt_text, "aa");
}

#[test]
fn running_esc_esc_cancels_but_single_esc_does_not() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.press(KeyCode::Esc);
    assert!(
        app.agent_running(),
        "first Esc should only arm the Lua Esc Esc sequence"
    );

    app.press(KeyCode::Esc);
    assert!(
        !app.agent_running(),
        "second Esc should resolve the Lua cancel sequence"
    );
}

#[test]
fn running_esc_esc_drains_queued_input_before_canceling() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.push_queued_message("queued steer".to_string());

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);

    let state = app.state();
    assert!(
        state.agent_running,
        "Esc Esc with queued input should preserve the active turn"
    );
    assert!(
        state.queued_inputs.is_empty(),
        "queued input should be drained instead of left pending"
    );
    assert_eq!(state.prompt_text, "queued steer");
}

#[test]
fn ctrl_c_clear_is_undoable_and_redoable() {
    let mut app = TestApp::builder().build();
    app.type_text("hello");

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.state().prompt_text, "");

    app.press_mod(KeyCode::Char('_'), KeyModifiers::CONTROL);
    assert_eq!(app.state().prompt_text, "hello");

    app.press_mod(KeyCode::Char('_'), KeyModifiers::ALT);
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn ctrl_c_right_after_a_clear_neither_quits_nor_cancels() {
    let ctrl_c = |app: &mut TestApp| app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

    let mut app = TestApp::builder().build();
    app.type_text("draft");
    ctrl_c(&mut app);
    ctrl_c(&mut app);
    assert!(!app.quit_requested());
    app.clock
        .advance(crate::app::scope_actions::CTRL_C_REPEAT_GRACE);
    ctrl_c(&mut app);
    assert!(app.quit_requested());

    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("draft");
    ctrl_c(&mut app);
    ctrl_c(&mut app);
    assert!(app.agent_running());
    app.clock
        .advance(crate::app::scope_actions::CTRL_C_REPEAT_GRACE);
    ctrl_c(&mut app);
    assert!(!app.agent_running());
}

#[test]
fn cmd_z_and_cmd_shift_z_undo_redo_prompt_edits() {
    let mut app = TestApp::builder().build();
    app.type_text("hello");
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

    app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER);
    assert_eq!(app.state().prompt_text, "hello");

    app.press_mod(
        KeyCode::Char('z'),
        KeyModifiers::SUPER.union(KeyModifiers::SHIFT),
    );
    assert_eq!(app.state().prompt_text, "");
}

#[test]
fn vim_insert_esc_bypasses_global_esc_prefix_on_focused_surface() {
    let mut app = TestApp::builder().with_vim(true).build();
    assert!(app.run_lua(
        r#"
            smelt.keymap.set("", "<Esc><Esc>", function()
                _G.esc_esc_hit = (_G.esc_esc_hit or 0) + 1
            end)
        "#
    ));
    app.tui.handle_resize(80, 16);
    app.session
        .push_block(smelt_transcript::transcript_model::Block::Text {
            content: "transcript row".to_string().into(),
        });
    app.render_silent();
    app.tui.app_focus = crate::app::AppFocus::Content;
    app.tui.ui.set_focus(crate::app::TRANSCRIPT_WIN);
    app.tui
        .transcript_win_mut()
        .configure(|c| c.vim_enabled = true);
    app.tui
        .transcript_win_mut()
        .set_vim_mode(smelt_edit::VimMode::Insert);

    app.press(KeyCode::Esc);

    assert_eq!(
        app.tui.transcript_win().vim_mode(),
        smelt_edit::VimMode::Normal
    );
    assert!(app.tui.timers.pending_chord.is_none());
    assert_eq!(app.lua_int_global("esc_esc_hit"), None);
}

#[test]
fn lua_keymap_prefix_enters_pending_state_until_match() {
    let mut app = TestApp::builder().with_vim(true).build();
    assert!(app.run_lua(
        r#"
            smelt.keymap.set_leader("<space>")
            smelt.keymap.set("n", "<leader>r", function()
                _G.leader_hit = (_G.leader_hit or 0) + 1
            end)
        "#
    ));
    app.tui
        .prompt_win_mut()
        .set_vim_mode(smelt_edit::VimMode::Normal);

    app.press(KeyCode::Char(' '));

    assert_eq!(app.state().prompt_text, "");
    assert!(app.tui.timers.pending_chord.is_some());
    app.tui.publish_diff_signals();
    assert_eq!(
        app.tui
            .core
            .signals
            .get::<String>("keymap_pending")
            .as_deref(),
        Some("<space>")
    );

    app.press(KeyCode::Char('r'));

    assert_eq!(app.lua_int_global("leader_hit"), Some(1));
    assert!(app.tui.timers.pending_chord.is_none());
}

#[test]
fn lua_keymap_prefix_clears_on_escape_cancel() {
    let mut app = TestApp::builder().with_vim(true).build();
    assert!(app.run_lua(
        r#"
            smelt.keymap.set_leader("<space>")
            smelt.keymap.set("n", "<leader>r", function()
                _G.leader_hit = (_G.leader_hit or 0) + 1
            end)
        "#
    ));
    app.tui
        .prompt_win_mut()
        .set_vim_mode(smelt_edit::VimMode::Normal);

    app.press(KeyCode::Char(' '));
    app.press(KeyCode::Esc);
    app.tui.publish_diff_signals();

    assert!(app.tui.timers.pending_chord.is_none());
    assert_eq!(
        app.tui
            .core
            .signals
            .get::<String>("keymap_pending")
            .as_deref(),
        Some("")
    );

    app.press(KeyCode::Char('r'));

    assert_eq!(app.lua_int_global("leader_hit"), None);
}

#[test]
fn lua_keymap_prefix_mismatch_passes_current_prompt_key() {
    let mut app = TestApp::builder().build();

    app.press(KeyCode::Esc);

    assert!(app.tui.timers.pending_chord.is_some());

    app.press(KeyCode::Char('a'));

    assert!(app.tui.timers.pending_chord.is_none());
    assert_eq!(app.state().prompt_text, "a");
    assert_eq!(app.prompt_cpos(), 1);
}

#[test]
fn vim_insert_plain_less_than_inserts_despite_named_key_prefixes() {
    let mut app = TestApp::builder()
        .with_vim(true)
        .with_mode(AgentMode::parse("write").unwrap())
        .build();

    app.press(KeyCode::Char('<'));

    assert!(app.tui.timers.pending_chord.is_none());
    assert_eq!(app.state().prompt_text, "<");
    assert_eq!(app.prompt_cpos(), 1);
}

#[test]
fn transient_escape_prefix_expires() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
            smelt.keymap.set("", "<Esc><Esc>", function()
                _G.esc_esc_hit = (_G.esc_esc_hit or 0) + 1
            end)
        "#
    ));

    app.press(KeyCode::Esc);
    assert!(app.tui.timers.pending_chord.is_some());

    app.feed_one(SourceEvent::Tick(501));
    app.tui.tick_runtime();

    assert!(app.tui.timers.pending_chord.is_none());
    assert_eq!(
        app.tui
            .core
            .signals
            .get::<String>("keymap_pending")
            .as_deref(),
        Some("")
    );

    app.press(KeyCode::Esc);

    assert_eq!(app.lua_int_global("esc_esc_hit"), None);
    assert!(app.tui.timers.pending_chord.is_some());
}

#[test]
fn modal_overlay_swallows_cmdline_open_key() {
    let mut app = TestApp::builder().build();
    let buf = app.tui.ui.buf_create(smelt_edit::BufCreateOpts::default());
    let win = app
        .tui
        .ui
        .win_open_split(buf, smelt_edit::WindowConfig::default())
        .expect("overlay test window opens");
    app.tui.ui.overlay_open(
        smelt_edit::Overlay::new(
            smelt_edit::LayoutTree::leaf(win),
            smelt_edit::Anchor::ScreenCenter,
        )
        .modal(true),
    );
    assert!(app.state().active_modal.is_some());

    app.press(KeyCode::Char(':'));

    let state = app.state();
    assert!(state.active_modal.is_some());
    assert!(
        !state.cmdline_open,
        "':' must stay inside overlay routing while a modal overlay is active"
    );
    assert_eq!(state.prompt_text, "");
}
