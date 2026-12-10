//! Plugin editor windows (`surface = "editable_text"`) through the real key
//! path: multi-line typing, paste, undo, Vim, and their events.

use super::*;

fn source(app: &mut TestApp) -> String {
    app.eval_lua::<String>("return editor_buf:source()")
        .expect("editor text readable")
}

fn open_editor(app: &mut TestApp, vim: bool) {
    assert!(app.run_lua(&format!(
        r#"
        _G.editor_buf = smelt.buf.new()
        _G.editor = smelt.win.new(editor_buf, {{ surface = "editable_text", vim_enabled = {vim} }})
        editor:on("text_changed", function(ev) _G.changed = ev.text end)
        editor:on("submit", function(ev) _G.submitted = ev.text end)
        smelt.overlay.new({{ layout = smelt.ui.leaf(editor), modal = true, width = 40, height = 6 }})
        editor:focus()
        "#
    )));
    app.render_silent();
}

#[test]
fn editor_window_edits_lines_with_undo() {
    let mut app = TestApp::builder().build();
    open_editor(&mut app, false);

    app.type_text("one");
    app.press(KeyCode::Enter);
    app.type_text("two");
    app.feed_one(SourceEvent::Term(Event::Paste(" a\r\nb".into())));
    assert_eq!(source(&mut app), "one\ntwo a\nb");
    assert_eq!(
        app.eval_lua::<String>("return _G.changed").unwrap(),
        "one\ntwo a\nb"
    );
    app.render_silent();
    assert!(app.screen_position("two a").is_some());

    app.press_mod(KeyCode::Char('_'), KeyModifiers::CONTROL);
    assert_eq!(source(&mut app), "one\ntwo");
    assert_eq!(
        app.eval_lua::<String>("return _G.changed").unwrap(),
        "one\ntwo"
    );
    // The prompt never sees the editor's keys.
    assert_eq!(app.tui.prompt_buf().source(), "");
}

#[test]
fn editor_window_runs_vim() {
    let mut app = TestApp::builder().with_vim(true).build();
    open_editor(&mut app, true);

    app.type_text("one");
    app.press(KeyCode::Enter);
    app.type_text("two");
    app.press(KeyCode::Esc);
    app.type_text("kdd");
    assert_eq!(source(&mut app), "two");
    app.type_char('u');
    assert_eq!(source(&mut app), "one\ntwo");

    app.press(KeyCode::Enter);
    assert_eq!(
        app.eval_lua::<String>("return _G.submitted").unwrap(),
        "one\ntwo"
    );

    // Esc in idle Normal mode passes on and closes the modal overlay.
    app.press(KeyCode::Esc);
    assert!(!app.eval_lua::<bool>("return editor:focused()").unwrap());
}

#[test]
fn editor_window_closes_on_wq_without_quitting() {
    let mut app = TestApp::builder().with_vim(true).build();
    open_editor(&mut app, true);

    app.type_char(':');
    assert_eq!(source(&mut app), ":");
    assert!(!app.state().cmdline_open);

    app.press(KeyCode::Esc);
    app.type_char(':');
    assert!(app.state().cmdline_open);
    app.type_text("wq");
    app.press(KeyCode::Enter);

    assert!(!app.eval_lua::<bool>("return editor:focused()").unwrap());
    assert!(!app.state().pending_quit);
}
