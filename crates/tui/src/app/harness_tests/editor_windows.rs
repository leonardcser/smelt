//! Plugin editor windows (`surface = "editable_text"`) through the real key
//! path: multi-line typing, paste, undo, Vim, and their events.

use super::*;

/// Real key dispatch and production frames, including wall time for visible syntax.
#[test]
#[ignore = "timed benchmark: file_editor_benchmark --ignored --nocapture"]
fn file_editor_benchmark() {
    use std::time::{Duration, Instant};
    fn paint(app: &mut TestApp) -> (Duration, Duration) {
        let start = Instant::now();
        let mut worst = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(10) {
            let frame = Instant::now();
            app.render_silent();
            worst = worst.max(frame.elapsed());
            if !app
                .ui_probe()
                .focused_window()
                .unwrap()
                .syntax
                .as_ref()
                .unwrap()
                .is_pending()
            {
                return (start.elapsed(), worst);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("syntax did not settle");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.rs");
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_vim(false)
        .build();
    app.set_terminal_size(120, 40);
    app.render_silent();
    let counting = smelt_perf::alloc::enabled();
    smelt_perf::alloc::enable();
    for (kib, width) in [(16, 64), (256, 64), (2048, 64), (2048, 8), (2048, 4096)] {
        let rows = (kib * 1024 - 128) / width;
        let line = if width == 8 {
            "foo(); \n".to_owned()
        } else {
            format!("let v = foo(); //{:w$}\n", "", w = width - 18)
        };
        assert_eq!(line.len(), width);
        std::fs::write(&path, line.repeat(rows)).unwrap();
        let mut open = Vec::new();
        let mut cold = Vec::new();
        let mut save = Vec::new();
        let mut edits = Vec::new();
        let mut frames = Vec::new();
        let mut paints = Vec::new();
        let mut worst = Vec::new();
        let mut moves = Vec::new();
        let mut splits = Vec::new();
        let mut undos = Vec::new();
        let mut edit_bytes = 0;
        let mut split_bytes = 0;
        for _ in 0..3 {
            let command = format!(
                "require('smelt.editor').location('bench.rs:{}:2', 'edit')",
                rows * 3 / 4
            );
            let start = Instant::now();
            app.run_lua_result(&command).unwrap();
            app.render_silent();
            open.push(start.elapsed());
            let (elapsed, peak) = paint(&mut app);
            cold.push(elapsed);
            worst.push(peak);
            // Likely colors show first. Let the worker confirm them, so that the
            // keys below are not timed against the end of the file opening.
            std::thread::sleep(Duration::from_secs(1));
            for _ in 0..8 {
                let before = smelt_perf::alloc::thread_snapshot().1;
                let start = Instant::now();
                app.type_char('x');
                edits.push(start.elapsed());
                let start = Instant::now();
                app.render_silent();
                frames.push(start.elapsed());
                edit_bytes += smelt_perf::alloc::thread_snapshot().1 - before;
                paints.push(paint(&mut app).0);
                let start = Instant::now();
                app.press(KeyCode::Down);
                app.render_silent();
                moves.push(start.elapsed());
            }
            // Paste is an independent undo unit. Split and rejoin the same row
            // without changing the saved fixture or coalescing with typing.
            for _ in 0..8 {
                let before = smelt_perf::alloc::thread_snapshot().1;
                let start = Instant::now();
                app.feed_one(SourceEvent::Term(Event::Paste("\n".into())));
                app.render_silent();
                splits.push(start.elapsed());
                split_bytes += smelt_perf::alloc::thread_snapshot().1 - before;
                let start = Instant::now();
                app.press_mod(KeyCode::Char('_'), KeyModifiers::CONTROL);
                app.render_silent();
                undos.push(start.elapsed());
            }
            paint(&mut app);
            let start = Instant::now();
            app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
            save.push(start.elapsed());
            app.press(KeyCode::Esc);
            app.render_silent();
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().len() as usize,
            rows * width + 24
        );
        println!("editor {kib}KiB {rows} rows x {width} bytes (us, p50/p95)");
        println!(
            "  allocated bytes/key incl. frame: insert={} split={}",
            edit_bytes / edits.len() as u64,
            split_bytes / splits.len() as u64
        );
        for (stage, mut samples) in [
            ("open+frame", open),
            ("cold syntax", cold),
            ("insert", edits),
            ("frame", frames),
            ("cold peak", worst),
            ("syntax+frame", paints),
            ("move+frame", moves),
            ("split+frame", splits),
            ("undo+frame", undos),
            ("save", save),
        ] {
            samples.sort();
            println!(
                "  {stage:<14} {:>8} / {:>8}",
                samples[samples.len() / 2].as_micros(),
                samples[(samples.len() * 95).div_ceil(100) - 1].as_micros()
            );
        }
    }
    smelt_perf::alloc::set_enabled(counting);
}

fn ex(app: &mut TestApp, name: &str) {
    app.type_char(':');
    app.type_text(name);
    app.press(KeyCode::Enter);
    app.render_silent();
}

#[test]
fn file_jumps_paint_cached_syntax_on_the_first_frame() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let text = "fn first_line() { let value = 123; }\n".to_owned()
        + &"fn middle() { let value = 42; }\n".repeat(9000)
        + "fn last_line() { let value = 456; }";
    std::fs::write(dir.path().join("jump.rs"), text).unwrap();
    for mode in ["open", "edit"] {
        let mut app = TestApp::builder()
            .with_cwd(dir.path())
            .with_vim(true)
            .build();
        app.set_terminal_size(100, 32);
        app.run_lua_result(&format!("smelt.cmd.run('{mode}', {{'jump.rs'}})"))
            .unwrap();
        for (keys, marker, warm) in [
            ("", "first_line", false),
            ("G", "last_line", false),
            ("gg", "first_line", true),
            ("G", "last_line", true),
        ] {
            app.type_text(keys);
            let start = Instant::now();
            let mut plain = 0;
            loop {
                let frame = app.render_to_frame();
                let row = frame
                    .rows
                    .iter()
                    .position(|line| line.contains(marker))
                    .unwrap_or_else(|| panic!("{mode} {keys}: {}", frame.text()));
                let col = frame.rows[row].split_once("fn ").unwrap().0.chars().count();
                // The block cursor can recolor the first cell independently of syntax.
                if frame.styles[row][col + 1].fg != frame.styles[row][col + 4].fg {
                    break;
                }
                plain += 1;
                assert!(
                    !warm && start.elapsed() < Duration::from_secs(5),
                    "{mode} {keys}: uncolored {marker} on frame {plain}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            println!(
                "{mode} {marker} warm={warm} elapsed={:?} plain={plain}",
                start.elapsed()
            );
        }
    }
}

#[test]
fn file_viewer_edits_exact_source_and_saves_from_vim() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.rs");
    std::fs::write(&path, "\u{feff}first\r\nabc\r\nlast").unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_vim(true)
        .build();
    app.run_lua_result("smelt.cmd.run('open', {'source.rs:2:2'})")
        .unwrap();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("abc"), "{frame}");
    app.type_text("iX");
    app.press(KeyCode::Esc);
    ex(&mut app, "q");
    assert!(
        app.render_to_frame().text().contains("aXbc"),
        "{}",
        app.render_to_frame().text()
    );
    ex(&mut app, "wq");
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "\u{feff}first\r\naXbc\r\nlast"
    );
    assert!(!app.state().pending_quit);
}

#[test]
fn file_save_refuses_an_agent_change_and_keeps_the_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    std::fs::write(&path, "original").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result("smelt.cmd.run('edit', {'note.md'})")
        .unwrap();
    app.render_silent();
    app.type_text("mine");
    std::fs::write(&path, "agent change").unwrap();
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.press(KeyCode::Esc);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("mine"), "{frame}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "agent change");
}

#[test]
fn file_link_can_be_pinned_and_insert_context_into_a_draft() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    std::fs::write(&path, "intro\nselected row").unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_vim(true)
        .build();
    app.set_terminal_size(140, 32);
    app.type_text("draft");
    app.tui
        .dispatch_span_action(smelt_core::buffer::SpanAction::OpenFile {
            path,
            line: Some(2),
            col: None,
        });
    app.render_silent();
    app.type_char('p');
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("selected row") && frame.contains("draft"),
        "{frame}"
    );
    app.run_lua_result("smelt.cmd.run('open', {'note.md:2'})")
        .unwrap();
    app.render_silent();
    app.type_char('a');
    let source = app.tui.prompt_buf().source();
    assert!(
        source.contains("draft") && source.contains("selected row") && !source.contains("intro"),
        "{source}"
    );
}

#[test]
fn pinning_preserves_the_editor_and_blocks_reload_until_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_vim(true)
        .build();
    app.set_terminal_size(140, 32);
    app.run_lua_result("smelt.cmd.run('edit', {'unsaved.txt'})")
        .unwrap();
    app.render_silent();
    let editor = app.ui_probe().focus().unwrap();
    app.type_text("ipreserve this");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('p'), KeyModifiers::ALT);
    app.render_silent();
    app.reload_lua();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("preserve this"), "{frame}");
    app.run_lua_result("smelt.cmd.run('edit', {'unsaved.txt'})")
        .unwrap();
    app.render_silent();
    app.press_mod(KeyCode::Char('p'), KeyModifiers::ALT);
    app.render_silent();
    assert_eq!(app.ui_probe().focus(), Some(editor));
    ex(&mut app, "q!");
    assert!(!dir.path().join("unsaved.txt").exists());
    assert!(!app.render_to_frame().text().contains("preserve this"));
}

#[test]
fn prompt_edited_full_screen_returns_to_the_draft() {
    let mut app = TestApp::builder().build();
    app.type_text("original");
    app.press_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    app.press_mod(KeyCode::Char('e'), KeyModifiers::CONTROL);
    app.render_silent();
    app.type_text("edited ");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.render_silent();
    assert_eq!(app.tui.prompt_buf().source(), "edited original");
}

#[test]
fn a_file_name_ending_in_a_number_opens_itself() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("report"), "first\nsecond").unwrap();
    std::fs::write(dir.path().join("report:2"), "named with a colon").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result("smelt.cmd.run('open', {'report:2'})")
        .unwrap();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("named with a colon"), "{frame}");
}

#[test]
fn links_open_with_the_editor_plugin_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    std::fs::write(&path, "linked text").unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("early.lua"),
        r#"smelt.builtins.disable({ plugins = { "editor" } })"#,
    )
    .unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_config_dir(&config)
        .build();
    app.tui
        .dispatch_span_action(smelt_core::buffer::SpanAction::OpenFile {
            path,
            line: None,
            col: None,
        });
    let frame = app.render_to_frame().text();
    assert!(frame.contains("linked text"), "{frame}");
}

#[test]
fn links_to_binary_files_open_in_the_system_application() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    std::fs::write(&path, b"\x89PNG\0\0").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result(
        "smelt.os.open_path = function(path) _G.launched = path; return { opened = true } end",
    )
    .unwrap();
    app.tui
        .dispatch_span_action(smelt_core::buffer::SpanAction::OpenFile {
            path: path.clone(),
            line: None,
            col: None,
        });
    let launched = app.eval_lua::<String>("return launched").unwrap();
    assert_eq!(std::path::Path::new(&launched), path);
}

#[test]
fn unsaved_edits_block_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_ephemeral(false)
        .build();
    app.run_lua_result("smelt.cmd.run('edit', {'new.txt'})")
        .unwrap();
    app.render_silent();
    app.type_text("keep me");
    let error = app.run_lua_result("smelt.restart()").unwrap_err();
    assert!(error.contains("unsaved edits"), "{error}");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.run_lua_result("smelt.restart()").unwrap();
    assert!(app.restart_argv().is_some());
}

#[test]
fn a_broken_unsaved_check_does_not_block_a_reload() {
    let mut app = TestApp::builder().build();
    app.run_lua_result("smelt.unsaved_check('broken', function() error('oops') end)")
        .unwrap();
    app.run_lua_result("_G.old_state = true").unwrap();
    app.reload_lua();
    assert!(app.eval_lua::<bool>("return old_state == nil").unwrap());
}

#[test]
fn file_editor_creates_new_files_and_preserves_indent() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result("smelt.cmd.run('edit', {'new.txt'})")
        .unwrap();
    app.render_silent();
    app.press(KeyCode::Tab);
    app.type_text("  first");
    app.press(KeyCode::Enter);
    app.type_text("second");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    let frame = app.render_to_frame().text();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new.txt"))
            .ok()
            .as_deref(),
        Some("\t  first\n\t  second"),
        "{frame}"
    );
}

#[test]
fn pinning_a_file_when_a_write_finishes_keeps_prompt_focus() {
    use protocol::TurnEvent;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(130, 30);
    app.run_lua_result(
        r#"smelt.events.on("tool_end", function(event)
            require("smelt.editor").open(event.args.file_path, { placement = "right", mode = "view", focus = false })
        end)"#,
    )
    .unwrap();
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            tool_name: "write_file".into(),
            invocation_id,
            call_id: "write".into(),
            args: std::collections::HashMap::from([("file_path".into(), serde_json::json!(path))]),
            called_at_ms: 0,
        },
    )));
    std::fs::write(&path, "sidebar content").unwrap();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "write_file".into(),
            invocation_id,
            call_id: "write".into(),
            result: protocol::ToolOutcome::ok("done"),
            elapsed_ms: Some(10),
        },
    )));
    wait_for_frame(&mut app, "sidebar content");
    app.type_text("still typing");
    assert_eq!(app.tui.prompt_buf().source(), "still typing");
}

#[test]
fn scratch_notes_save_on_dismiss_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result(include_str!(
        "../../../../../docs/shots/gallery/scratch.lua"
    ))
    .unwrap();
    app.run_lua_result("smelt.cmd.run('scratch', {'notes'})")
        .unwrap();
    wait_for_frame(&mut app, "notes");
    app.type_text("remember me");
    app.press(KeyCode::Esc);
    assert!(!app.render_to_frame().text().contains("remember me"));
    app.run_lua_result("smelt.cmd.run('scratch', {'notes'})")
        .unwrap();
    wait_for_frame(&mut app, "remember me");
}

#[test]
fn recent_file_restores_the_cursor_across_tabs_and_wide_characters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unicode.txt");
    std::fs::write(&path, "first\n\t中文word").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.run_lua_result("smelt.cmd.run('open', {'unicode.txt:2:4'})")
        .unwrap();
    app.render_silent();
    app.type_char('q');
    app.run_lua_result("smelt.cmd.run('open')").unwrap();
    wait_for_frame(&mut app, "unicode.txt");
    app.press(KeyCode::Enter);
    wait_for_frame(&mut app, "word");
    app.type_text("iX");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "first\n\t中文Xword");
}

#[test]
fn standalone_edit_stays_open_until_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_cli_command("edit", &["plain.txt"])
        .build();
    app.render_silent();
    app.dispatch_ui_window_events(false);
    wait_for_frame(&mut app, "plain.txt");
    app.type_text("content");
    app.press(KeyCode::Esc);
    app.settle_frame();
    assert!(!app.state().pending_quit);
    assert!(app.render_to_frame().text().contains("content"));
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.press(KeyCode::Esc);
    app.settle_frame();
    assert!(app.state().pending_quit, "{}", app.render_to_frame().text());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("plain.txt")).unwrap(),
        "content"
    );
}

#[test]
fn standalone_open_views_a_file_past_the_editing_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("big.log"),
        "a line of the log\n".repeat(200_000),
    )
    .unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_cli_command("open", &["big.log:150000"])
        .build();
    app.render_silent();
    app.dispatch_ui_window_events(false);
    wait_for_frame(&mut app, "150000");
    app.type_char('q');
    app.settle_frame();
    assert!(app.state().pending_quit);
}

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
