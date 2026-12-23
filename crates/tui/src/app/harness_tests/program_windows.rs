//! Programs in windows through the real key, mouse and reload paths.

use super::*;
use crossterm::event::{MouseButton, MouseEventKind};

/// Echoes keys as `cat -v` spells them: `^X` for Ctrl+X, `^[` for Escape.
const ECHO: &str = "stty raw -echo; echo ready; exec cat -v";

/// Paint and deliver what programs did until the screen shows `text`.
fn wait_for_screen(app: &mut TestApp, text: &str) -> String {
    wait_until(app, text, |app| app.render_to_frame().text().contains(text))
}

fn wait_until(app: &mut TestApp, what: &str, mut done: impl FnMut(&mut TestApp) -> bool) -> String {
    let deadline = wait_deadline();
    while !done(app) {
        while let Some(event) = app.try_recv_app_event() {
            app.handle_app_event(event);
        }
        app.settle_lua();
        let frame = app.render_to_frame().text();
        assert!(
            std::time::Instant::now() < deadline,
            "missing {what}:\n{frame}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    app.render_to_frame().text()
}

/// Open `script` with `smelt.program.open`, as Lua global `program`. The title
/// keeps the script itself off the screen.
fn open(app: &mut TestApp, script: &str, opts: &str) {
    app.run_lua_result(&format!(
        "program = smelt.program.open({{ 'sh', '-c', [[{script}]] }}, {{ title = 'a program', {opts} }})"
    ))
    .unwrap();
    app.render_silent();
}

/// Whether the Lua expression `code` holds.
fn holds(app: &mut TestApp, code: &str) -> bool {
    app.run_lua_result(&format!("held = ({code}) and 1 or 0"))
        .unwrap();
    app.lua_int_global("held") == Some(1)
}

fn browse(app: &mut TestApp) {
    app.press_mod(KeyCode::Char('\\'), KeyModifiers::CONTROL);
    app.press_mod(KeyCode::Char('n'), KeyModifiers::CONTROL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn program_gets_every_key_but_the_chord_that_browses_its_output() {
    let mut app = TestApp::builder().build();
    app.run_lua_result("smelt.keymap.set('', 'a', function() stolen = true end)")
        .unwrap();
    open(&mut app, ECHO, "");
    wait_for_screen(&mut app, "ready");

    app.type_text("aq");
    app.press(KeyCode::Esc);
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    // The start of the chord reaches the program once the next key breaks it.
    app.press_mod(KeyCode::Char('\\'), KeyModifiers::CONTROL);
    app.type_char('x');
    wait_for_screen(&mut app, "aq^[^C^\\x");
    assert!(!holds(&mut app, "stolen == true"));

    browse(&mut app);
    assert!(holds(&mut app, "program:browsing()"));
    app.type_text("kj");
    app.type_char('i');
    assert!(!holds(&mut app, "program:browsing()"));
    app.feed_one(SourceEvent::Term(Event::Paste("pasted".into())));
    wait_for_screen(&mut app, "^\\xpasted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_mode_binds_keys_of_one_window_or_of_every_program() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.keymap.set("t", "<F5>", function() everywhere = 1 end)
        smelt.keymap.timeout("<C-a>", 50)
        smelt.keymap.scope("pane", {
            extends = "program", actions = { leave = "Leave the pane" },
            keys = { { "t", "<C-a>x", "leave" } },
        })
        "#,
    )
    .unwrap();
    open(&mut app, ECHO, "");
    wait_for_screen(&mut app, "ready");
    app.press_mod(KeyCode::Char('a'), KeyModifiers::CONTROL);
    app.type_char('x');
    wait_for_screen(&mut app, "^Ax");

    app.run_lua_result("program:win():scope('pane', { leave = function() left = 1 end })")
        .unwrap();
    // A chord that is not completed in time goes to the program.
    app.press_mod(KeyCode::Char('a'), KeyModifiers::CONTROL);
    app.feed_one(SourceEvent::Tick(51));
    app.type_char('x');
    wait_for_screen(&mut app, "^Ax^Ax");
    assert_eq!(app.lua_int_global("left"), None);
    app.press_mod(KeyCode::Char('a'), KeyModifiers::CONTROL);
    app.type_char('x');
    assert_eq!(app.lua_int_global("left"), Some(1));

    app.press(KeyCode::F(5));
    assert_eq!(app.lua_int_global("everywhere"), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_program_leaves_its_output_until_the_view_closes() {
    let mut app = TestApp::builder().build();
    open(&mut app, ECHO, "");
    wait_for_screen(&mut app, "ready");
    browse(&mut app);
    app.press_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let screen = wait_for_screen(&mut app, "ended by signal 1");
    assert!(screen.contains("ready"), "{screen}");
    app.type_char('q');
    assert!(app.state().app_focus == AppFocus::Prompt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_keeps_the_program_of_a_named_window_the_config_declares() {
    let config = tempfile::tempdir().unwrap();
    let pane = "pane = smelt.program.new({ 'sh', '-c', [[SCRIPT]] }, { name = 'pane' })
        smelt.overlay.new({
            name = 'pane', modal = false, width = 40, height = 5,
            layout = smelt.ui.leaf(pane:win()),
        })
        pane:win():focus()"
        .replace("SCRIPT", ECHO);
    let mut app = TestApp::builder().with_config_dir(config.path()).build();
    // While the config loads, only a window from before the reload is there.
    let error = "loaded, reason = pcall(smelt.program.new, { 'true' }, { name = 'pane' })";
    std::fs::write(config.path().join("init.lua"), error).unwrap();
    app.reload_lua();
    assert!(holds(
        &mut app,
        "not loaded and tostring(reason):find('cannot start while the config loads')"
    ));

    app.run_lua_result(&pane).unwrap();
    app.render_silent();
    wait_for_screen(&mut app, "ready");
    app.type_text("before ");
    wait_for_screen(&mut app, "before");
    std::fs::write(config.path().join("init.lua"), &pane).unwrap();
    app.reload_lua();
    app.type_text("after");
    wait_for_screen(&mut app, "before after");
    assert!(holds(&mut app, "#smelt.program.list() == 1"));

    std::fs::write(config.path().join("init.lua"), "").unwrap();
    app.reload_lua();
    assert!(holds(&mut app, "#smelt.program.list() == 0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_stays_open_after_the_program_for_its_output_or_failure() {
    let mut app = TestApp::builder().build();
    let closes = |app: &mut TestApp, script: &str, keep: &str, code: i64| {
        let on_close = "on_close = function(status) code = status.code end";
        open(app, script, &format!("{keep} {on_close}"));
        wait_until(app, "the page to close", |app| {
            app.lua_int_global("code") == Some(code)
        });
        assert!(app.state().app_focus == AppFocus::Prompt);
    };
    let full_screen = "printf '\\033[?1049h full screen \\033[?1049l'";
    closes(&mut app, full_screen, "", 0);
    closes(&mut app, "echo done; exit 3", "keep = 'never',", 3);
    closes(&mut app, "echo done", "keep = 'failed',", 0);

    app.run_lua_result("code = nil").unwrap();
    open(
        &mut app,
        "exit 4",
        "keep = 'failed', on_close = function(status) code = status.code end",
    );
    wait_for_screen(&mut app, "exit 4");
    assert_eq!(app.lua_int_global("code"), None);
    app.press(KeyCode::Esc);
    wait_until(&mut app, "the page to close", |app| {
        app.lua_int_global("code") == Some(4)
    });
    assert!(app.state().app_focus == AppFocus::Prompt);

    open(&mut app, "echo some output", "");
    let screen = wait_for_screen(&mut app, "exit 0");
    assert!(screen.contains("some output"), "{screen}");
    assert!(holds(&mut app, "program:text() == 'some output'"));
    app.press(KeyCode::Esc);
    assert!(app.state().app_focus == AppFocus::Prompt);

    // The output keeps every column the program had.
    open(
        &mut app,
        "for i in $(seq $(stty size | cut -d' ' -f2)); do printf %s $((i % 10)); done",
        "",
    );
    let screen = wait_for_screen(&mut app, "exit 0");
    assert!(screen.contains(&"1234567890".repeat(8)), "{screen}");
    app.press(KeyCode::Esc);
    assert!(app.state().app_focus == AppFocus::Prompt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wheel_and_drag_browse_the_output_of_a_program_that_ignores_the_mouse() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    open(
        &mut app,
        "for i in $(seq 100); do echo line $i.; done; exec cat",
        "",
    );
    wait_for_screen(&mut app, "line 100.");
    let at = app.screen_position("line 95.").unwrap();

    app.mouse(MouseEventKind::ScrollUp, at);
    assert!(holds(&mut app, "program:browsing()"));
    wait_until(&mut app, "scrollback", |app| {
        app.mouse(MouseEventKind::ScrollUp, at);
        app.advance_animation(50);
        !app.render_to_frame().text().contains("line 100.")
    });
    wait_until(&mut app, "the program", |app| {
        app.mouse(MouseEventKind::ScrollDown, at);
        app.advance_animation(50);
        !holds(app, "program:browsing()")
    });

    let at = app.screen_position("line 95.").unwrap();
    app.mouse(MouseEventKind::Down(MouseButton::Left), at);
    assert!(!holds(&mut app, "program:browsing()"));
    app.mouse(MouseEventKind::Drag(MouseButton::Left), (at.0 + 7, at.1));
    assert!(holds(&mut app, "program:browsing()"));
    app.mouse(MouseEventKind::Up(MouseButton::Left), (at.0 + 7, at.1));
    assert_eq!(app.transcript_last_copy().as_deref(), Some("line 95."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn program_that_reads_the_mouse_gets_it_in_its_own_cells() {
    let mut app = TestApp::builder().build();
    open(
        &mut app,
        &format!("printf '\\033[?1002h\\033[?1006h'; {ECHO}"),
        "",
    );
    wait_for_screen(&mut app, "ready");
    let (column, row) = app.screen_position("ready").unwrap();
    app.mouse(MouseEventKind::Down(MouseButton::Left), (column + 2, row));
    app.mouse(MouseEventKind::Drag(MouseButton::Left), (column + 3, 0));
    app.mouse(MouseEventKind::Up(MouseButton::Left), (column + 3, row + 1));
    app.mouse(MouseEventKind::ScrollUp, (column, row));
    wait_for_screen(&mut app, "^[[<0;3;1M^[[<32;4;1M^[[<0;4;2m^[[<64;1;1M");
    assert!(!holds(&mut app, "program:browsing()"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_program_holds_back_quitting() {
    let mut app = TestApp::builder().build();
    open(&mut app, ECHO, "");
    wait_for_screen(&mut app, "ready");
    assert!(!app.tui.confirm_quit());
    app.run_lua_result("program:win():close()").unwrap();
    app.render_silent();
    assert!(holds(&mut app, "#smelt.program.list() == 0"));
    wait_until(&mut app, "the end of the program", |app| {
        holds(app, "(program:status() or {}).signal == 1")
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ex_bang_runs_a_shell_command_on_a_page_that_esc_closes() {
    let mut app = TestApp::builder().build();
    app.run_lua_result("smelt.cmd.run(':!printf \"%s-\" a b; test -t 0 && echo tty')")
        .unwrap();
    wait_for_screen(&mut app, "a-b-tty");
    wait_for_screen(&mut app, "exit 0");
    app.press(KeyCode::Esc);
    assert!(app.state().app_focus == AppFocus::Prompt);
}
