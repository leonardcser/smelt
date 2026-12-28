use super::*;
use smelt_test_support::bench;

fn fixture_app() -> (tempfile::TempDir, TestApp) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.rs"), "fn alpha_preview() {}\n").unwrap();
    std::fs::write(dir.path().join("beta.txt"), "beta preview\n").unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result("smelt.settings.file_icons = true")
        .unwrap();
    (dir, app)
}

#[test]
fn file_completion_detects_only_the_token_at_the_cursor() {
    let mut app = TestApp::builder().build();
    let lua = app.tui.lua.lua();
    let internal = smelt_core::lua::module::internal_api_root(lua).unwrap();
    let prompt: mlua::Table = internal.get("prompt").unwrap();
    let token: mlua::Function = prompt.get("__token").unwrap();
    lua.globals().set("prompt_token", token).unwrap();
    app.run_lua_result(
        r#"
        local register = smelt.prompt.register_completer
        local file
        smelt.prompt.register_completer = function(spec) file = spec end
        package.loaded["smelt.completers.file"] = nil
        require("smelt.completers.file")
        smelt.prompt.register_completer = register
        assert(file.input == "token")
        local cases = {
          { "", 0, false },
          { "@", 0, 0 },
          { "@", 1, 0 },
          { "x @file", 2, 2 },
          { "@file tail", 5, 0 },
          { "@file tail", 6, false },
          { "@file tail", 10, false },
          { "x@file", 6, false },
          { "@@file", 6, false },
          { "@old\nplain", 10, false },
          { "α @中", 7, 3 },
          { string.rep("old text\n", 100000) .. "@file", 900005, 900000 },
        }
        for _, case in ipairs(cases) do
          smelt.prompt.set_text(case[1])
          smelt.prompt.set_cursor(case[2])
          local token, start = prompt_token()
          local anchor = file.detect(token, case[2] - start)
          assert((anchor and start + anchor or false) == case[3], case[1]:sub(-40))
        end
        "#,
    )
    .unwrap();
}

#[test]
fn enter_runs_the_command_on_the_selected_path() {
    let (_dir, mut app) = fixture_app();
    app.type_text("/edi");
    app.press(KeyCode::Tab);
    wait_for_frame(&mut app, "alpha.rs");
    app.type_text("alrs:1:3");
    wait_for_frame(&mut app, "alpha.rs");
    app.press(KeyCode::Tab);
    wait_until(&mut app, "the selected path", |app| {
        app.advance_animation(100);
        app.prompt_source() == "/edit alpha.rs:1:3"
    });
    assert!(!app.has_pickers());
    app.press(KeyCode::Enter);
    wait_for_frame(&mut app, "alpha_preview");
    app.press_mod(KeyCode::Char('q'), KeyModifiers::ALT);
    app.type_text("/edit alrs");
    wait_for_frame(&mut app, "alpha.rs");
    app.press(KeyCode::Enter);
    wait_for_frame(&mut app, "alpha_preview");
    app.press_mod(KeyCode::Char('q'), KeyModifiers::ALT);
    app.type_text("/edit alrs");
    wait_for_frame(&mut app, "alpha.rs");
    app.press(KeyCode::Esc);
    assert!(!app.has_pickers());
    app.press(KeyCode::Enter);
    let frame = wait_for_frame(&mut app, "alrs");
    assert!(!frame.contains("alpha_preview"), "{frame}");
    app.assert_invariants();
}

#[test]
fn enter_keeps_a_path_typed_in_full() {
    let (dir, mut app) = fixture_app();
    std::fs::create_dir_all(dir.path().join("src/inner")).unwrap();
    std::fs::write(dir.path().join("src/note"), "").unwrap();
    std::fs::create_dir(dir.path().join("src/notes")).unwrap();
    app.run_lua_result(
        r#"
        smelt.cmd.register('probe', function(ctx) chosen = ctx.args[1] end,
            { spec = { args = 'PATH' }, complete = { 'path' } })
    "#,
    )
    .unwrap();
    for (path, neighbor) in [("./src/", "inner/"), ("./src/note", "notes/")] {
        app.type_text(&format!("/probe {path}"));
        wait_for_frame(&mut app, neighbor);
        app.press(KeyCode::Enter);
        app.settle_lua();
        assert_eq!(app.eval_lua::<String>("return chosen").unwrap(), path);
    }
}

#[test]
fn enter_waits_for_the_rows_of_the_typed_path() {
    for (query, opened) in [("beta", "beta preview"), ("gamma", "gamma")] {
        let (_dir, mut app) = fixture_app();
        mock_pending_file_search(&mut app);
        app.type_text("/edit ");
        wait_for_frame(&mut app, "alpha.rs");
        app.type_text(query);
        app.press(KeyCode::Enter);
        assert_eq!(app.prompt_source(), format!("/edit {query}"));
        app.run_lua_result("search_ready = true").unwrap();
        app.advance_animation(16);
        assert_eq!(app.prompt_source(), "");
        let frame = wait_for_frame(&mut app, opened);
        assert!(!frame.contains("alpha_preview"), "{frame}");
    }
}

#[test]
fn command_completion_uses_operand_kinds_and_quotes_parsed_paths() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join("my 'note'.rs"), "hi").unwrap();
    app.run_lua_result(
        r#"
        smelt.cmd.register('probe', function(ctx) chosen = ctx.rest[2] end,
            { spec = { args = 'DESTINATION', rest = 'INPUTS' }, complete = { 'dir', rest = 'path' } })
    "#,
    )
    .unwrap();
    app.type_text("/probe sc");
    wait_for_frame(&mut app, "src/");
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "/probe src/");
    app.type_text(" -- alpha.rs \"./mnt");
    wait_for_frame(&mut app, "my 'note'.rs");
    app.press(KeyCode::Tab);
    assert_eq!(
        app.prompt_source(),
        r#"/probe src/ -- alpha.rs "./my 'note'.rs""#
    );
    app.press(KeyCode::Enter);
    app.settle_lua();
    app.run_lua_result(r#"assert(chosen == "./my 'note'.rs", chosen)"#)
        .unwrap();
}

#[test]
fn command_providers_follow_registration_and_keep_literal_file_names() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join("report:23"), "").unwrap();
    std::fs::write(dir.path().join("report"), "").unwrap();
    app.run_lua_result(
        r#"
        local spec = { args = 'FILE' }
        old = smelt.cmd.register('probe', function() end, { spec = spec, complete = {
          function(query) return {items = {{label = 'custom/' .. query}}} end,
        } })
    "#,
    )
    .unwrap();
    app.type_text("/probe rpt");
    wait_for_frame(&mut app, "custom/rpt");
    app.press(KeyCode::Esc);
    app.run_lua_result(
        r#"
        replacement = smelt.cmd.register('probe', function() end, {
          spec = { args = 'INPUT' }, complete = { 'file' },
        })
        old:remove()
        smelt.prompt.set_text('/probe ./rpt:2')
    "#,
    )
    .unwrap();
    wait_for_frame(&mut app, "report:23");
    app.press(KeyCode::Tab);
    assert_eq!(app.prompt_source(), "/probe ./report:23");
    app.run_lua_result(
        r#"
        replacement:remove()
        smelt.cmd.register('probe', function() end, { spec = { args = 'FILE' } })
        smelt.prompt.set_text('/probe ./rpt')
    "#,
    )
    .unwrap();
    app.settle_lua();
    assert!(!app.has_pickers());
}

#[test]
fn file_finder_rearranges_live_controls_and_keeps_selection() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        ui.source('files', 'root', function(ctx)
            local p = ctx.parts
            return ui.vbox({
                { p.input, height = 1 },
                { ui.hbox({{ p.preview, width = '50%' }, { p.list, width = 'fill' }}), height = 'fill' },
            })
        end)
        smelt.settings.editor.default = 'external'
        smelt.terminal.open_editor = function(path) opened_file = path; return true end
        smelt.cmd.run('files')
        "#,
    ).unwrap();
    let frame = wait_for_frame(&mut app, "alpha_preview");
    let col = |s| frame.lines().find_map(|line| line.find(s)).unwrap();
    assert!(col("alpha_preview") < col("alpha.rs"), "{frame}");
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    wait_until(&mut app, "the selected file", |app| {
        app.run_lua_result("assert(opened_file:match('alpha.rs$'))")
            .is_ok()
    });
    app.assert_invariants();
}

#[test]
fn file_finder_reflows_the_preview_while_dragging_its_header() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let (_dir, mut app) = fixture_app();
    app.set_terminal_size(48, 30);
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    wait_for_frame(&mut app, "alpha_preview");
    app.type_text("alp");
    wait_for_frame(&mut app, "1 of ");
    app.mouse(Down(Left), (24, 0));
    app.mouse(Drag(Left), (24, 12));
    app.render_silent();
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("alpha_preview"), "{frame}");
    assert!(
        frame.contains("alpha.rs") && frame.contains(" alp "),
        "{frame}"
    );
    app.mouse(Drag(Left), (24, 0));
    app.mouse(Up(Left), (24, 0));
    let frame = wait_for_frame(&mut app, "alpha_preview");
    assert!(frame.contains(" alp "), "{frame}");
    app.assert_invariants();
}

#[test]
fn file_finder_keeps_input_and_result_visible_on_short_screens() {
    let (_dir, mut app) = fixture_app();
    app.set_terminal_size(48, 4);
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    let frame = wait_for_frame(&mut app, "alpha.rs");
    assert!(
        frame.lines().any(|row| row.starts_with(" find files")),
        "{frame}"
    );
    app.type_text("alp");
    for (width, height) in [(48, 6), (48, 25), (120, 20)] {
        app.set_terminal_size(width, height);
        let frame = wait_for_frame(&mut app, "1 of ");
        let rows: Vec<_> = frame.lines().collect();
        let input = rows
            .iter()
            .position(|row| row.starts_with(" alp "))
            .unwrap();
        assert!(rows[input - 2].contains("alpha.rs"), "{frame}");
        for row in [rows[input - 1], rows[input + 1]] {
            let rule = row.split('│').next().unwrap();
            assert!(
                rule.starts_with('─') && rule.chars().all(|c| c == '─'),
                "{frame}"
            );
            assert_eq!(row.contains('│'), width == 120, "{frame}");
        }
    }
}

#[test]
fn a_previewed_file_read_again_keeps_the_view() {
    let (dir, mut app) = fixture_app();
    let path = dir.path().join("beta.txt");
    std::fs::write(
        &path,
        format!("old row{}\n", " wide".repeat(20)).repeat(200),
    )
    .unwrap();
    app.run_lua_result(&format!(
        r#"
        targets = {{ {{ path = {path:?} }} }}
        previewed = smelt.win.new(smelt.buf.new(), {{ surface = "readonly_text", vim_enabled = true, wrap = false }})
        preview = require("smelt.widgets.file_preview").new(previewed)
        smelt.overlay.new({{ layout = smelt.ui.leaf(previewed), modal = true, width = 40, height = 12 }})
        previewed:focus()
        preview:show(targets)
        "#
    ))
    .unwrap();
    wait_for_frame(&mut app, "old row");
    app.type_text("Gkkk");
    app.run_lua_result("previewed:pan(2)").unwrap();
    app.render_silent();
    let view =
        "local s = previewed:scroll(); return s.top .. ':' .. s.left .. ':' .. previewed:cursor()";
    let before = app.eval_lua::<String>(view).unwrap();
    assert!(before.ends_with(":2:197"), "{before}");

    std::fs::write(
        &path,
        format!("new row{}\n", " wide".repeat(20)).repeat(200),
    )
    .unwrap();
    app.run_lua_result("preview:forget(); preview:show(targets)")
        .unwrap();
    wait_for_frame(&mut app, "w row");
    assert_eq!(app.eval_lua::<String>(view).unwrap(), before);
}

#[test]
fn picker_returns_to_the_same_result_after_editing_inside_smelt() {
    let (dir, mut app) = fixture_app();
    app.run_lua_result("smelt.cmd.run('files', {'beta'})")
        .unwrap();
    wait_for_frame(&mut app, "beta preview");
    app.press(KeyCode::Enter);
    app.render_silent();
    app.type_text("iupdated ");
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    app.press(KeyCode::Esc);
    let frame = wait_for_frame(&mut app, "updated beta preview");
    assert!(frame.contains("beta.txt"), "{frame}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("beta.txt")).unwrap(),
        "updated beta preview\n"
    );
    app.press(KeyCode::Esc);
    assert!(!app.render_to_frame().text().contains("beta preview"));
}

#[test]
fn file_finder_search_preview_accept_and_dismiss() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join("beta.txt"), "beta preview\n".repeat(318)).unwrap();
    let source_column = |frame: &str, marker: &str| {
        frame
            .lines()
            .find_map(|row| {
                row.split_once(marker)
                    .map(|(prefix, _)| prefix.chars().count())
            })
            .unwrap()
    };
    app.run_lua_result(
        r#"
        smelt.settings.editor.default = 'external'
        smelt.terminal.open_editor = function(path) opened_file = path; return true end
        smelt.cmd.run("files")
        "#,
    )
    .unwrap();
    let frame = wait_for_frame(&mut app, "alpha_preview");
    let alpha_column = source_column(&frame, "fn alpha_preview");
    let alpha_row = frame
        .lines()
        .position(|row| row.contains("alpha.rs"))
        .unwrap();
    let beta_row = frame
        .lines()
        .position(|row| row.contains("beta.txt"))
        .unwrap();
    assert!(beta_row < alpha_row, "{frame}");
    app.press(KeyCode::Up);
    let frame = wait_for_frame(&mut app, "beta preview");
    assert_eq!(
        source_column(&frame, "beta preview"),
        alpha_column,
        "{frame}"
    );
    app.advance_animation(500);
    assert!(app.render_to_frame().text().contains("beta preview"));
    app.press(KeyCode::Down);
    wait_for_frame(&mut app, "alpha_preview");
    app.type_text("beta");
    let frame = wait_for_frame(&mut app, "beta preview");
    assert!(!frame.contains("alpha.rs"), "{frame}");
    assert!(!frame.contains("alpha_preview"), "{frame}");
    let frame = app.render_to_frame();
    for (marker, highlighted) in [("beta.txt", true), ("beta preview", false)] {
        let row = frame
            .rows
            .iter()
            .position(|row| row.contains(marker))
            .unwrap();
        let col = source_column(&frame.rows[row], marker);
        assert_eq!(
            frame.styles[row][col].bold != frame.styles[row][col + 4].bold,
            highlighted,
            "{}",
            frame.text()
        );
    }
    app.press(KeyCode::Enter);
    app.run_lua_result("assert(opened_file == 'beta.txt' or opened_file:match('/beta.txt$'), tostring(opened_file))")
        .unwrap();
    assert!(!app.render_to_frame().text().contains(" preview "));
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    let frame = wait_for_frame(&mut app, "beta preview");
    let alpha_row = frame
        .lines()
        .position(|row| row.contains("alpha.rs"))
        .unwrap();
    let beta_row = frame
        .lines()
        .position(|row| row.contains("beta.txt"))
        .unwrap();
    assert!(alpha_row < beta_row, "{frame}");
    app.press(KeyCode::Esc);
    assert!(!app.render_to_frame().text().contains(" preview "));
}

#[test]
fn file_finder_matches_directory_and_filename_in_either_order() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join("src/gamma.rs"), "unique preview").unwrap();
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    wait_for_frame(&mut app, "alpha_preview");
    app.type_text("gamma src");
    wait_for_frame(&mut app, "unique preview");
    let frame = app.render_to_frame();
    let row = frame
        .rows
        .iter()
        .position(|s| s.contains("src/gamma.rs"))
        .unwrap_or_else(|| panic!("{}", frame.text()));
    let col = frame.rows[row]
        .split_once("src/gamma.rs")
        .unwrap()
        .0
        .chars()
        .count();
    let styles = &frame.styles[row];
    assert_ne!(styles[col].bold, styles[col + 3].bold);
    assert_eq!(styles[col].bold, styles[col + 4].bold);
    assert_ne!(styles[col + 4].bold, styles[col + 9].bold);
}

#[test]
fn file_finder_has_no_default_bindings_and_starts_with_a_query() {
    let (_dir, mut app) = fixture_app();
    app.fire_launch_ready();
    app.run_lua_result(
        r#"
        assert(#smelt.keymap.prefixes('<leader>f', 'n') == 0)
        smelt.cmd.run('files', {'beta'})
    "#,
    )
    .unwrap();
    let frame = wait_for_frame(&mut app, "beta preview");
    assert!(!frame.contains("alpha.rs"), "{frame}");
    assert!(!frame.contains("find files"), "{frame}");
    // Typing continues the query.
    app.type_text(".txt");
    let frame = wait_for_frame(&mut app, "beta.txt");
    assert!(frame.contains("beta.txt"), "{frame}");
}

/// `smelt search alpha`: the picker fills the terminal without an outer
/// frame, Enter edits a match and comes back to it, and Esc ends the process.
#[test]
fn standalone_search_edits_matches_and_quits_when_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.rs"), "fn alpha_preview() {}\n").unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_cli_command("search", &["alpha"])
        .build();
    app.set_terminal_size(120, 20);
    app.render_silent();
    app.dispatch_ui_window_events(false);
    app.run_lua_result(
        r#"
        smelt.settings.editor.default = 'external'
        smelt.terminal.open_editor = function(path, opts)
          opened = { path, opts.line }
          assert(smelt.fs.write(path, smelt.fs.read(path) .. "-- saved in the editor\n"))
          return true
        end
        "#,
    )
    .unwrap();
    let frame = wait_for_frame(&mut app, "alpha_preview");
    let rows: Vec<&str> = frame.lines().collect();
    assert!(
        rows[0].starts_with("─ search ") && !frame.contains('┌'),
        "{frame}"
    );

    app.press(KeyCode::Enter);
    app.run_lua_result("assert(opened[1]:match('alpha.rs$') and opened[2] == 1)")
        .unwrap();
    let frame = wait_for_frame(&mut app, "saved in the editor");
    assert!(frame.contains("alpha.rs:1"), "{frame}");
    assert!(!app.tui.quit_is_pending());

    app.press(KeyCode::Esc);
    app.settle_frame();
    assert!(app.tui.quit_is_pending());
    assert_eq!(app.tui.exit_status().map(|exit| exit.code), None);
}

#[test]
fn file_finder_counter_uses_total_matches_without_overlapping_query() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result(r#"
        smelt.files.search = function(query)
            if query == '' then
                return { items = { { label = 'alpha.rs', path = 'alpha.rs' } }, total_matched = 2777, total_files = 2777 }
            end
            return { items = {}, total_matched = 0, total_files = 2777 }
        end
        smelt.cmd.run('files')
    "#).unwrap();
    let frame = wait_for_frame(&mut app, "alpha_preview");
    assert!(frame.contains("2777 files"), "{frame}");
    app.type_text(&"query".repeat(30));
    let frame = wait_for_frame(&mut app, "0 of 2777");
    // The count ends the query row; the long query scrolls under it.
    let row = frame.lines().find(|row| row.contains("0 of 2777")).unwrap();
    assert!(row.contains("query"), "{frame}");
    let input = row.split('│').next().unwrap();
    assert!(input.ends_with("query 0 of 2777 "), "{frame}");
    assert!(frame.contains("no matching files"), "{frame}");
}

fn mock_pending_file_search(app: &mut TestApp) {
    app.run_lua_result(r#"
        search_ready = false
        local items = {
            { label = 'alpha.rs', path = 'alpha.rs', kind = 'file' },
            { label = 'beta.txt', path = 'beta.txt', kind = 'file' },
        }
        smelt.files.search = function(query)
            if query == '' then return { items = items, total_matched = 2, total_files = 2 } end
            if not search_ready then return { items = {}, searching = true, message = 'searching files…' } end
            if query == 'beta' then return { items = { items[2] }, total_matched = 1, total_files = 2 } end
            return { items = {}, total_matched = 0, total_files = 2, message = 'no matching files' }
        end
    "#).unwrap();
}

#[test]
fn file_finder_keeps_stale_results_until_search_completes() {
    for command in ["{}", "{'--git'}"] {
        let (_dir, mut app) = fixture_app();
        mock_pending_file_search(&mut app);
        app.run_lua_result(&format!("smelt.cmd.run('files', {command})"))
            .unwrap();
        wait_for_frame(&mut app, "alpha_preview");
        app.type_text("beta");
        let frame = app.render_to_frame().text();
        assert!(
            frame.contains("alpha.rs") && frame.contains("alpha_preview"),
            "{frame}"
        );
        assert!(!frame.contains("no matching files"), "{frame}");
        assert!(frame.contains("2 files"), "{frame}");
        app.run_lua_result("search_ready = true").unwrap();
        let frame = app.advance_animation(16).text();
        assert!(!frame.contains("alpha.rs"), "{frame}");
        wait_for_frame(&mut app, "beta preview");
        assert!(frame.contains("1 of 2"), "{frame}");
        app.type_text("!");
        let frame = wait_for_frame(&mut app, "no matching files");
        assert!(frame.contains("0 of 2"), "{frame}");
    }
}

#[test]
fn file_completion_opens_on_the_first_frame_after_results_arrive() {
    let (_dir, mut app) = fixture_app();
    mock_pending_file_search(&mut app);
    app.run_lua_result("smelt.prompt.set_text('@beta')")
        .unwrap();
    assert!(!app.has_pickers());
    app.run_lua_result("search_ready = true").unwrap();
    let frame = app.advance_animation(16).text();
    assert!(frame.contains("beta.txt"), "{frame}");
}

#[test]
fn file_finder_at_completion_keeps_stale_results() {
    let (_dir, mut app) = fixture_app();
    mock_pending_file_search(&mut app);
    app.type_text("@");
    wait_for_frame(&mut app, "alpha.rs");
    app.type_text("beta");
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("alpha.rs") && frame.contains("beta.txt"),
        "{frame}"
    );
    assert!(!frame.contains("searching files"), "{frame}");
    app.run_lua_result("search_ready = true").unwrap();
    let frame = app.advance_animation(16).text();
    assert!(
        frame.contains("beta.txt") && !frame.contains("alpha.rs"),
        "{frame}"
    );
    app.type_text("!");
    wait_for_frame(&mut app, "no matching files");
}

#[test]
fn file_finder_refreshes_idle_results_without_polling_every_frame() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result(
        r#"
        calls = 0
        smelt.files.search = function()
            calls = calls + 1
            local path = calls == 1 and 'alpha.rs' or 'beta.txt'
            return { items = {{ label = path, path = path }}, total_matched = 1, total_files = 1 }
        end
        smelt.cmd.run('files')
    "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("alpha.rs"));
    app.advance_animation(500);
    assert_eq!(app.lua_int_global("calls"), Some(1));
    assert!(app.advance_animation(500).text().contains("beta.txt"));
    app.press(KeyCode::Esc);
    app.advance_animation(1000);
    assert_eq!(app.lua_int_global("calls"), Some(2));
}

#[test]
fn file_finder_icon_settings_and_palette() {
    for (enabled, colors, light) in [
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let (_dir, mut app) = fixture_app();
        app.run_lua_result(&format!(
            r#"
            smelt.settings.file_icons = {enabled}
            smelt.settings.file_icon_colors = {colors}
            local spec = smelt.theme.spec('default')
            spec.light = {light}
            smelt.theme.apply(spec)
        "#
        ))
        .unwrap();
        app.run_lua_result("smelt.cmd.run('files')").unwrap();
        wait_for_frame(&mut app, "alpha.rs");
        let frame = app.render_to_frame();
        let row = frame
            .rows
            .iter()
            .position(|row| row.contains("alpha.rs"))
            .unwrap();
        let icon_col = frame.rows[row].chars().position(|ch| ch == '\u{e68b}');
        assert_eq!(icon_col.is_some(), enabled, "{}", frame.text());
        if let Some(col) = icon_col {
            let label_col = col + 2;
            if colors {
                let (r, g, b) = if light {
                    (0x6f, 0x52, 0x42)
                } else {
                    (0xde, 0xa5, 0x84)
                };
                assert_eq!(
                    frame.styles[row][col].fg,
                    Some(smelt_core::style::Color::Rgb { r, g, b })
                );
                assert_ne!(frame.styles[row][col].fg, frame.styles[row][label_col].fg);
            } else {
                assert_eq!(frame.styles[row][col].fg, frame.styles[row][label_col].fg);
            }
        }
    }
}

#[test]
fn file_finder_empty_and_binary_previews() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join("binary.dat"), b"hello\0world").unwrap();
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    app.type_text("binary");
    wait_for_frame(&mut app, "binary file");
    app.press(KeyCode::Esc);
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    app.type_text("no_such_file");
    wait_for_frame(&mut app, "no matching files");
    app.press(KeyCode::Enter);
    assert!(app.render_to_frame().text().contains("no matching files"));
    app.press(KeyCode::Esc);
    app.set_terminal_size(50, 18);
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    let frame = wait_for_frame(&mut app, "alpha.rs");
    assert!(!frame.contains(" preview "), "{frame}");
}

#[test]
fn file_finder_git_excludes_untracked_files() {
    let (dir, mut app) = fixture_app();
    std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(dir.path().join("ignored.txt"), "tracked despite ignore\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "alpha.rs"],
        vec!["add", "-f", "ignored.txt"],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
    }
    app.run_lua_result("smelt.cmd.run('files', {'--git'})")
        .unwrap();
    let frame = wait_for_frame(&mut app, "alpha_preview");
    assert!(frame.contains("alpha.rs"), "{frame}");
    assert!(!frame.contains("beta.txt"), "{frame}");
    assert!(frame.contains("ignored.txt"), "{frame}");
    assert!(frame.contains("2 files"), "{frame}");
    app.type_text("ignored");
    let frame = wait_for_frame(&mut app, "tracked despite ignore");
    assert!(frame.contains("1 of 2"), "{frame}");
    app.press(KeyCode::Esc);
}

#[test]
fn file_finder_uses_search_root_from_repository_subdirectory() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("nested");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(dir.path().join("root.rs"), "fn root_preview() {}\n").unwrap();
    for args in [["init", "-q"], ["add", "root.rs"]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
    }
    for args in ["{}", "{'--git'}"] {
        let mut app = TestApp::builder().with_cwd(&sub).build();
        app.set_terminal_size(120, 30);
        app.run_lua_result(&format!(
            r#"
            smelt.settings.editor.default = 'external'
            smelt.terminal.open_editor = function(path) opened_file = path; return true end
            smelt.cmd.run('files', {args})
        "#
        ))
        .unwrap();
        wait_for_frame(&mut app, "root_preview");
        app.press(KeyCode::Enter);
        let expected = std::fs::canonicalize(dir.path()).unwrap().join("root.rs");
        app.run_lua_result(&format!(
            "assert(opened_file == {:?}, opened_file)",
            expected.to_str().unwrap()
        ))
        .unwrap();
    }
}

#[test]
fn file_finder_search_errors_close_overlay_without_poll_leak() {
    let (_dir, mut app) = fixture_app();
    app.run_session_lua(
        r#"
        for _, source in ipairs({ 'bogus', false, 42, {} }) do
            local ok, err = pcall(smelt.files.search, '', { source = source })
            assert(not ok and tostring(err):find('smelt.files.SearchOpts.source: ', 1, true), tostring(err))
        end
    "#,
    )
    .unwrap();
    app.run_lua_result(
        r#"
        calls = 0
        smelt.files.search = function(_, opts)
            assert(opts.source == 'git' and opts.limit == 500 and not opts.include_dirs)
            calls = calls + 1
            return { items = {}, status = 'error', message = 'fixture Git error' }
        end
        smelt.cmd.run('files', {'--git'})
    "#,
    )
    .unwrap();
    assert!(!app.render_to_frame().text().contains(" preview "));
    app.advance_animation(1000);
    app.run_lua_result("assert(calls == 1)").unwrap();
    app.run_lua_result("smelt.cmd.run('files', {'--git'})")
        .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(calls == 2)").unwrap();
}

#[test]
fn file_finder_editor_reports_missing_file_or_terminal() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result(
        r#"
        local ok, err = smelt.terminal.open_editor('missing.rs')
        assert(not ok and err:find('not a file', 1, true), err)
        ok, err = smelt.terminal.open_editor('alpha.rs')
        assert(not ok and err:find('unavailable without a terminal', 1, true), err)
    "#,
    )
    .unwrap();
}

/// A workspace of real source files: every `smelt-core` source, each tagged
/// with a first line naming it so a frame tells which file is previewed.
fn source_tree_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src");
    copy_tree(&source, dir.path(), |relative, text| {
        format!("// bench {}\n{text}", relative.display())
    });
    dir
}

/// Copies every file under `from` into `to`, passing each through `edit`
/// with its relative path. Returns the bytes written.
fn copy_tree(
    from: &std::path::Path,
    to: &std::path::Path,
    edit: impl Fn(&std::path::Path, String) -> String,
) -> usize {
    let mut bytes = 0;
    let mut stack = vec![from.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path.strip_prefix(from).unwrap();
            let target = to.join(relative);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            let text = edit(relative, std::fs::read_to_string(&path).unwrap());
            bytes += text.len();
            std::fs::write(&target, text).unwrap();
        }
    }
    bytes
}

/// The file the preview shows, from its `// bench <path>` marker.
fn previewed(frame: &str) -> Option<String> {
    let (_, rest) = frame.split_once("// bench ")?;
    Some(rest.split_whitespace().next()?.to_string())
}

/// What users do in the file finder: hold an arrow key and wait for the
/// preview. Frame cost is one terminal-loop iteration; preview latency adds
/// timer delays on a virtual clock, so it counts debounce waits too.
#[test]
#[ignore = "timed benchmark: cargo xtask bench files"]
fn file_finder_benchmark() {
    let dir = source_tree_fixture();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(200, 55);
    app.animate_with_virtual_clock();
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    wait_for_frame(&mut app, "// bench ");

    // Held key: a frame per repeat, 30 ms apart. A frame is stale when the
    // preview still changes once timers settle.
    let mut frames = Vec::new();
    let mut stale = 0;
    for i in 0..300 {
        let start = std::time::Instant::now();
        app.press(if i % 100 < 50 {
            KeyCode::Up
        } else {
            KeyCode::Down
        });
        let shown = previewed(&app.advance_animation(30).text());
        frames.push(start.elapsed());
        if shown != previewed(&app.advance_animation(500).text()) {
            stale += 1;
        }
    }
    bench::record_durations("files", "finder", "held_key_frame", &frames);
    bench::record(
        "files",
        "finder",
        "stale_previews",
        "count",
        &[f64::from(stale)],
    );

    // One key press, then a frame every 1 ms until the preview changes. The
    // latency is the timer wait plus the wall time of the press and of the
    // frame that painted the new preview.
    let mut latencies = Vec::new();
    let mut preview_frames = Vec::new();
    for i in 0..100 {
        let before = previewed(&app.advance_animation(500).text());
        let start = std::time::Instant::now();
        app.press(if i % 20 < 10 {
            KeyCode::Up
        } else {
            KeyCode::Down
        });
        let press = start.elapsed();
        let mut waited = 0;
        let painted = loop {
            let start = std::time::Instant::now();
            let frame = app.advance_animation(1).text();
            let elapsed = start.elapsed();
            if previewed(&frame) != before || waited >= 1000 {
                break elapsed;
            }
            waited += 1;
        };
        preview_frames.push(painted);
        latencies.push(press + painted + Duration::from_millis(waited));
    }
    bench::record_durations("files", "finder", "preview_frame", &preview_frames);
    bench::record_durations("files", "finder", "key_to_preview", &latencies);
    app.press(KeyCode::Esc);
}

/// Typing searches over 8 copies of the `smelt-core` sources, then browsing
/// the results. Search time is wall time until the counter stops showing
/// progress; frames run every 1 ms meanwhile.
#[test]
#[ignore = "timed benchmark: cargo xtask bench files"]
fn code_search_benchmark() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_tree_fixture();
    let bytes: usize = (0..8)
        .map(|copy| {
            copy_tree(
                source.path(),
                &dir.path().join(format!("copy{copy}")),
                |_, text| text,
            )
        })
        .sum();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(200, 55);
    app.animate_with_virtual_clock();
    // Warm the file index the way a session does before the first search.
    app.run_lua_result("smelt.files.search('', { cwd = smelt.os.cwd() })")
        .unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while let Err(error) = app
        .run_lua_result(
            "local s = smelt.files.search('', { cwd = smelt.os.cwd() }).status; assert(s == 'ready', s)",
        )
    {
        assert!(std::time::Instant::now() < deadline, "{error}");
        app.feed_one(SourceEvent::LuaWakeup);
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("  corpus: {} MiB", bytes >> 20);
    // The last query stays open for browsing below.
    for query in ["fn ", "unwrap()", "LineDecoration", "zzzz_no_match", "self"] {
        app.run_lua_result("smelt.cmd.run('search')").unwrap();
        wait_for_frame(&mut app, "type to search");
        let start = std::time::Instant::now();
        let mut first = None;
        app.type_text(query);
        let counter = loop {
            app.feed_one(SourceEvent::LuaWakeup);
            let frame = app.advance_animation(1).text();
            if first.is_none() && frame.contains(".rs:") {
                first = Some(start.elapsed());
            }
            // Read the completed count beside the query, not the preview.
            if let Some(count) = frame
                .lines()
                .filter_map(|row| row.trim_start().strip_prefix(query))
                .filter_map(|row| row.split('│').next())
                .find(|row| row.contains("match") && !row.contains('%'))
            {
                break count.trim().to_owned();
            }
            assert!(start.elapsed() < Duration::from_secs(30), "{frame}");
        };
        println!("  search {query}: {counter}");
        let case = format!("code-search-{}", query.trim());
        if let Some(first) = first {
            bench::record_durations("files", &case, "first_row", &[first]);
        }
        bench::record_durations("files", &case, "done", &[start.elapsed()]);
        if query != "self" {
            app.press(KeyCode::Esc);
        }
    }

    // Browse the `self` results: one frame per held-key repeat, and the frame
    // that paints each new preview.
    let mut frames = Vec::new();
    for i in 0..300 {
        let start = std::time::Instant::now();
        app.press(if i % 100 < 50 {
            KeyCode::Down
        } else {
            KeyCode::Up
        });
        app.advance_animation(30);
        frames.push(start.elapsed());
    }
    bench::record_durations("files", "code-search", "held_key_frame", &frames);
    app.press(KeyCode::Esc);
}

#[test]
fn file_finder_drops_preview_when_terminal_narrows() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    wait_for_frame(&mut app, "alpha_preview");
    app.set_terminal_size(50, 18);
    app.render_silent();
    app.dispatch_ui_window_events(false);
    let frame = wait_for_frame(&mut app, "alpha.rs");
    assert!(!frame.contains("alpha_preview"), "{frame}");
    app.set_terminal_size(50, 30);
    app.render_silent();
    app.dispatch_ui_window_events(false);
    let frame = wait_for_frame(&mut app, "alpha_preview");
    assert!(
        frame.find("alpha_preview").unwrap() < frame.find("alpha.rs").unwrap(),
        "{frame}"
    );
    app.set_terminal_size(120, 30);
    app.render_silent();
    app.dispatch_ui_window_events(false);
    let frame = wait_for_frame(&mut app, "alpha_preview");
    assert!(
        frame
            .lines()
            .any(|row| row.contains('│') && row.contains("alpha_preview")),
        "{frame}"
    );
}

fn search_fixture() -> (tempfile::TempDir, TestApp) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let body: String = (1..=60)
        .map(|i| format!("    let filler_{i} = {i};\n"))
        .collect();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        format!("fn spawn() {{\n    let task = async_task();\n{body}    run(task);\n}}\n"),
    )
    .unwrap();
    std::fs::write(dir.path().join("notes.txt"), "no match here\nTask list\n").unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    (dir, app)
}

#[test]
fn finders_switch_between_all_projects_and_each_one() {
    let dir = tempfile::tempdir().unwrap();
    let front = dir.path().join("frontend");
    let back = dir.path().join("backend");
    for (path, file) in [(&front, "page.rs"), (&back, "server.rs")] {
        std::fs::create_dir(path).unwrap();
        std::fs::write(
            path.join(file),
            format!("fn shared_name() {{}} // {file}\n"),
        )
        .unwrap();
    }
    let mut app = TestApp::builder().with_cwd(&front).build();
    app.set_terminal_size(120, 30);
    app.run_lua_task("assert(smelt.workspace.attach('../backend'))")
        .unwrap();
    for (command, all, one) in [
        ("smelt.cmd.run('files', {'rs'})", "2 files", "1 file "),
        (
            "smelt.cmd.run('search', {'shared_name'})",
            "2 matches",
            "1 match ",
        ),
    ] {
        app.run_lua_result(command).unwrap();
        // The count is of the results, so wait for it before reading rows.
        let expect = |app: &mut TestApp, title: &str, count: &str, absent: &str| {
            wait_for_frame(app, count);
            let frame = app.render_to_frame().text();
            assert!(frame.contains(title), "{frame}");
            assert!(absent.is_empty() || !frame.contains(absent), "{frame}");
        };
        expect(&mut app, "all projects", all, "");
        app.press_mod(KeyCode::Char('j'), KeyModifiers::ALT);
        expect(&mut app, "frontend 1/2", one, "server.rs");
        app.press_mod(KeyCode::Char('j'), KeyModifiers::ALT);
        wait_for_frame(&mut app, "server.rs");
        expect(&mut app, "backend 2/2", one, "page.rs");
        app.press_mod(KeyCode::Char('j'), KeyModifiers::ALT);
        expect(&mut app, "all projects", all, "");
        app.press_mod(KeyCode::Char('k'), KeyModifiers::ALT);
        expect(&mut app, "backend 2/2", one, "page.rs");
        app.press(KeyCode::Esc);
    }
}

#[test]
fn search_warms_distant_hits_in_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let body =
        "fn first_hit() {}\n".to_owned() + &"fn filler() {}\n".repeat(6000) + "fn last_hit() {}\n";
    std::fs::write(dir.path().join("hits.rs"), body).unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result("smelt.cmd.run('search', {'_hit'})")
        .unwrap();
    wait_for_frame(&mut app, "  1 fn first_hit");
    let ui = app.ui_probe();
    let win = ui.named_win("smelt.search.preview").unwrap();
    let source = ui.win(win).unwrap().row_source().unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while source.rows(6001..6002, ui.theme())[0].spans.len() <= 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "second hit was not warmed"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    app.press(KeyCode::Up);
    let frame = app.render_to_frame();
    assert!(
        frame.text().contains("6002 fn last_hit"),
        "{}",
        frame.text()
    );
}

#[test]
fn search_shows_a_scrollbar_beside_overflowing_results() {
    let (_dir, mut app) = search_fixture();
    app.run_lua_result("smelt.cmd.run('search')").unwrap();
    wait_for_frame(&mut app, "type to search");
    app.type_text("filler");
    wait_for_frame(&mut app, "60 matches");
    let frame = app.render_to_frame();
    let rows: Vec<usize> = (0..frame.rows.len())
        .filter(|&row| frame.rows[row].contains("src/lib.rs:"))
        .collect();
    let edge = frame.rows[rows[0]]
        .chars()
        .position(|c| c == '│')
        .expect("split divider")
        - 1;
    let probe = app.ui_probe();
    let edge_bg = |row: usize| frame.styles[row][edge].bg;
    assert_eq!(
        edge_bg(rows[0]),
        probe.theme().get("SmeltScrollbarTrack").bg,
        "{}",
        frame.text()
    );
    assert_eq!(
        edge_bg(*rows.last().unwrap()),
        probe.theme().get("SmeltScrollbarThumb").bg,
        "{}",
        frame.text()
    );
}

#[test]
fn search_lists_matching_lines_and_previews_each_at_its_line() {
    let (_dir, mut app) = search_fixture();
    app.run_lua_result(
        r#"
        smelt.settings.file_icons = true
        smelt.settings.editor.default = 'external'
        smelt.terminal.open_editor = function(path, opts) opened = { path, opts and opts.line }; return true end
        smelt.cmd.run("search")
        "#,
    )
    .unwrap();
    wait_for_frame(&mut app, "type to search");
    app.type_text("task");
    wait_for_frame(&mut app, "3 matches");
    let frame = wait_for_frame(&mut app, "  2 Task list");
    // Matches read upward from the input in path order, with file icons,
    // and the first one is previewed.
    let rows: Vec<&str> = frame.lines().collect();
    let row = |needle: &str| rows.iter().position(|row| row.contains(needle)).unwrap();
    let first = row("notes.txt:2:1: Task list");
    assert_eq!(
        row("src/lib.rs:2:9: let task = async"),
        first - 1,
        "{frame}"
    );
    assert_eq!(row("src/lib.rs:63:9: run(task);"), first - 2, "{frame}");
    assert!(rows[first + 1].starts_with('─'), "{frame}");
    assert!(rows[first - 1].contains("\u{e68b} src/lib.rs"), "{frame}");
    assert!(frame.contains("  2 Task list"), "{frame}");
    let preview_source = |app: &TestApp| {
        let probe = app.ui_probe();
        let win = probe.named_win("smelt.search.preview").unwrap();
        std::sync::Arc::clone(probe.win(win).unwrap().row_source().unwrap())
    };
    app.press(KeyCode::Up);
    wait_for_frame(&mut app, "   2     let task");
    let lib = preview_source(&app);
    app.press(KeyCode::Up);
    wait_for_frame(&mut app, "  63     run(task);");
    // Hits in one file share its preview, so its syntax is parsed once.
    assert!(std::sync::Arc::ptr_eq(&lib, &preview_source(&app)));
    let frame = app.render_to_frame();
    let cell = |needle: &str, offset: usize| {
        let row = frame
            .rows
            .iter()
            .position(|row| row.contains(needle))
            .unwrap();
        let byte = frame.rows[row].find(needle).unwrap();
        let col = frame.rows[row][..byte].chars().count() + offset;
        frame.styles[row][col]
    };
    let list_match = cell("src/lib.rs:63:9: run(task);", 21);
    let preview_match = cell("  63     run(task);", 13);
    let preview_plain = cell("  63     run(task);", 9);
    let other_line = cell("  62     let filler", 9);
    // Matches share the search highlight in both panes; the focused line
    // and the selected row get the cursor-line background.
    assert_eq!(list_match, preview_match);
    assert_ne!(preview_match.bg, preview_plain.bg);
    assert!(preview_plain.bg.is_some());
    assert_eq!(preview_plain.fg, other_line.fg);
    assert_eq!(other_line.bg, None);
    assert_eq!(cell("src/lib.rs:63:9", 0).bg, preview_plain.bg);
    assert_eq!(cell("src/lib.rs:2:9", 0).bg, None);
    // A taller list grows fill rows above; the selection stays on its match.
    app.set_terminal_size(120, 40);
    let frame = app.advance_animation(50);
    let row = |needle: &str| {
        frame
            .rows
            .iter()
            .position(|row| row.contains(needle))
            .unwrap()
    };
    let first = row("notes.txt:2:1");
    assert!(frame.rows[first + 1].starts_with('─'), "{}", frame.text());
    let selected = row("src/lib.rs:63:9");
    let col = frame.rows[selected].find("src").unwrap();
    let col = frame.rows[selected][..col].chars().count();
    assert!(frame.styles[selected][col].bg.is_some(), "{}", frame.text());
    app.press(KeyCode::Enter);
    app.run_lua_result(
        "assert(opened[1]:match('/src/lib.rs$') and opened[2] == 63, tostring(opened[1]))",
    )
    .unwrap();
}

#[test]
fn search_git_covers_tracked_files_and_reports_no_matches() {
    let (dir, mut app) = search_fixture();
    for args in [vec!["init", "-q"], vec!["add", "src/lib.rs"]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
    }
    app.run_lua_result("smelt.cmd.run('search', {'--git'})")
        .unwrap();
    wait_for_frame(&mut app, "type to search");
    app.type_text("task");
    let frame = wait_for_frame(&mut app, "2 matches");
    assert!(!frame.contains("notes.txt"), "{frame}");
    app.type_text("_nowhere");
    let frame = wait_for_frame(&mut app, "no matches");
    assert!(frame.contains("0 matches"), "{frame}");
    assert!(!frame.contains("async_task"), "{frame}");
    app.press(KeyCode::Esc);
    assert!(!app.render_to_frame().text().contains(" preview "));
}

/// A mistyped flag reports an error instead of becoming the query.
#[test]
fn search_rejects_unknown_flags() {
    let (_dir, mut app) = fixture_app();
    app.run_lua_result("smelt.cmd.run('search', {'--regx', 'alpha'})")
        .unwrap();
    let frame = wait_for_frame(&mut app, "/search: unexpected argument '--regx' found");
    assert!(!frame.contains(" preview "), "{frame}");
}

/// `smelt search --regex`: the query is a regular expression in the
/// results and the preview.
#[test]
fn standalone_search_regex_flag_reads_query_as_pattern() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.rs"), "fn alpha_preview() {}\n").unwrap();
    let mut app = TestApp::builder()
        .with_cwd(dir.path())
        .with_cli_command("search", &["--regex", "alpha_pre+view"])
        .build();
    app.set_terminal_size(120, 20);
    app.render_silent();
    app.dispatch_ui_window_events(false);
    let frame = wait_for_frame(&mut app, "1 match");
    assert!(frame.contains("alpha.rs:1:4"), "{frame}");
}

/// The highlighted result and the last row above the filter rule.
fn search_selection(frame: &smelt_edit::SnapshotFrame) -> (Option<usize>, usize) {
    let bottom = (1..frame.rows.len())
        .find(|&row| frame.rows[row].starts_with('─'))
        .unwrap();
    let selected = (1..bottom).find(|&row| frame.styles[row][2].bg.is_some());
    (selected, bottom - 1)
}

#[test]
fn search_selection_stays_on_the_bottom_row_while_typing() {
    let dir = tempfile::tempdir().unwrap();
    // Enough files that matches arrive over several publishes.
    for file in 0..2000 {
        let body: String = (0..5)
            .map(|i| format!("let task_{i} = {file};\n"))
            .collect();
        std::fs::write(dir.path().join(format!("f{file:04}.rs")), body).unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result("smelt.cmd.run('search')").unwrap();
    let frame = wait_for_frame(&mut app, "type to search");
    let (selected, bottom) = search_selection(&app.render_to_frame());
    assert_eq!(selected, Some(bottom), "{frame}");
    for ch in "task_3".chars() {
        app.type_text(&ch.to_string());
        let deadline = smelt_test_support::wait::deadline();
        loop {
            app.feed_one(SourceEvent::LuaWakeup);
            let frame = app.advance_animation(1);
            let text = frame.text();
            if text.contains("f0000.rs:") {
                let (selected, bottom) = search_selection(&frame);
                assert_eq!(selected, Some(bottom), "{text}");
                assert!(frame.rows[bottom].contains("f0000.rs:"), "{text}");
                let counter = text.lines().find(|row| row.contains(" match")).unwrap();
                if !counter.contains('%') {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "{text}");
        }
    }
    app.type_text("zz");
    let frame = wait_for_frame(&mut app, "no matches");
    let (selected, bottom) = search_selection(&app.render_to_frame());
    assert_eq!(selected, Some(bottom), "{frame}");
}

#[test]
fn file_finder_divider_drag_resizes_results_and_preview() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (_dir, mut app) = fixture_app();
    app.run_lua_result("smelt.cmd.run('files')").unwrap();
    wait_for_frame(&mut app, "alpha_preview");
    let preview_rect = |app: &TestApp| {
        let win = app.ui_probe().named_win("smelt.files.preview").unwrap();
        app.ui_probe().win(win).unwrap().viewport.unwrap().rect
    };
    let before = preview_rect(&app);
    for (kind, delta) in [
        (MouseEventKind::Down(MouseButton::Left), 0),
        (MouseEventKind::Drag(MouseButton::Left), -10),
        (MouseEventKind::Up(MouseButton::Left), -10),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row: before.y + 4,
            column: (before.x - 1).saturating_add_signed(delta),
            modifiers: KeyModifiers::NONE,
        })));
        app.render_silent();
    }
    let after = preview_rect(&app);
    assert_eq!(
        after.width,
        before.width + 10,
        "{}",
        app.render_to_frame().text()
    );
}
