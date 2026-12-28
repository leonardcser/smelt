//! Keymap scopes through the real key path: user bindings over scope
//! defaults, inheritance, chords in overlays, modes derived from the focused
//! window, and the generated scope reference in the docs.

use super::*;
use std::path::{Path, PathBuf};

fn count(app: &mut TestApp, global: &str) -> i64 {
    app.eval_lua::<i64>(&format!("return _G.{global} or 0"))
        .expect("counter readable")
}

#[test]
fn user_bindings_override_and_hide_inherited_dialog_keys() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        smelt.keymap.set("n", "x", "close", { scope = "dialog.view" })
        smelt.keymap.unset("n", "q", { scope = "dialog.view" })
        smelt.dialog.new({ title = "viewer", panels = { { smelt.ui.text({ text = "read only", interactive = true }) } }, scope = "dialog.viewer" })
        "#
    ));
    assert_eq!(
        app.eval_lua::<String>("return table.concat(smelt.keymap.active(), ',')")
            .unwrap(),
        "dialog.viewer,viewer"
    );
    app.type_char('q');
    assert!(
        app.state().active_modal.is_some(),
        "an unset default should no longer close the viewer"
    );
    app.type_char('x');
    assert!(
        app.state().active_modal.is_none(),
        "a binding on the parent scope should close the viewer"
    );
}

#[test]
fn help_sections_use_the_full_width_between_margins() {
    let mut app = TestApp::builder().build();
    app.run_lua_result("smelt.cmd.run('help')").unwrap();
    // A single column and two columns with an odd cell left to share.
    for width in [60, 140] {
        app.set_terminal_size(width, 18);
        app.render_silent();
        app.dispatch_ui_window_events(false);
        let frame = app.render_to_frame();
        let heading = &frame.rows[1];
        assert!(heading.starts_with(" typing "), "{heading}");
        assert_eq!(
            heading.trim_end().chars().count(),
            usize::from(width) - 1,
            "{heading}"
        );
    }
}

#[test]
fn which_key_overlays_the_transcript_until_the_chord_completes() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        require("smelt.plugins.which_key")
        smelt.keymap.set("", "<F8>x", function() _G.chord_hits = 1 end, { description = "Finish chord" })
        "#,
    )
    .unwrap();
    app.render_silent();
    let transcript = app.split_rect(crate::app::TRANSCRIPT_WIN).unwrap();

    app.press(KeyCode::F(8));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("finish chord"), "{frame}");
    assert_eq!(app.split_rect(crate::app::TRANSCRIPT_WIN), Some(transcript));

    app.type_char('x');
    assert_eq!(count(&mut app, "chord_hits"), 1);
    assert!(!app.render_to_frame().text().contains("finish chord"));
    assert_eq!(app.split_rect(crate::app::TRANSCRIPT_WIN), Some(transcript));
}

#[test]
fn which_key_lists_pane_keys_but_not_a_key_that_acts_on_its_own() {
    for vim in [false, true] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.run_lua_result(r#"require("smelt.plugins.which_key")"#)
            .unwrap();
        for (code, modifiers, listed) in [
            (KeyCode::Esc, KeyModifiers::NONE, false),
            (KeyCode::Char('w'), KeyModifiers::CONTROL, true),
        ] {
            app.press_mod(code, modifiers);
            let frame = app.render_to_frame().text();
            assert_eq!(frame.contains("─ keys ─"), listed, "{code:?}\n{frame}");
            app.feed_one(SourceEvent::Tick(1000));
        }
    }
}

#[test]
fn abandoned_chord_routes_the_final_key_once_and_can_keep_a_matching_suffix() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        smelt.keymap.set('', '<F8>az', function() error('unexpected binding') end)
        smelt.keymap.set('', 'ab', function() suffix_hits = (suffix_hits or 0) + 1 end)
        smelt.keymap.set('', 'x', function() hits = (hits or 0) + 1; return false end)
    "#,
    )
    .unwrap();
    app.press(KeyCode::F(8));
    app.type_text("ab");
    assert_eq!(count(&mut app, "suffix_hits"), 1);
    app.press(KeyCode::F(8));
    app.type_char('x');
    assert_eq!(count(&mut app, "hits"), 1);
    assert_eq!(app.prompt_source(), "x");
}

#[test]
fn prompt_leaf_shortcuts_yield_to_continuations_but_win_on_mismatch() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.keymap.set('', '<F8>ab', function() chord_hits = (chord_hits or 0) + 1 end)
        for _, key in ipairs({'a', 'b', 'x'}) do
            smelt.prompt.win:key(key, function() leaf_hits = (leaf_hits or 0) + 1 end)
        end
    "#,
    )
    .unwrap();
    app.press(KeyCode::F(8));
    app.type_text("ab");
    assert_eq!(count(&mut app, "chord_hits"), 1);
    assert_eq!(count(&mut app, "leaf_hits"), 0);
    app.press(KeyCode::F(8));
    app.type_text("xab");
    assert_eq!(count(&mut app, "chord_hits"), 1);
    assert_eq!(count(&mut app, "leaf_hits"), 3);
}

#[test]
fn declined_chord_keeps_a_longer_prefix_or_yields_to_the_leaf() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local function decline() declines = (declines or 0) + 1; return false end
        smelt.keymap.set('', '<F8>a', decline)
        smelt.keymap.set('', '<F8>a<Esc>', function() complete = true end)
        smelt.keymap.set('', '<F8>x', decline)
        smelt.prompt.win:key('x', function() leaf = (leaf or 0) + 1 end)
    "#,
    )
    .unwrap();
    app.press(KeyCode::F(8));
    app.type_char('a');
    app.press(KeyCode::Esc);
    assert!(app.eval_lua::<bool>("return complete").unwrap());
    app.press(KeyCode::F(8));
    app.type_char('x');
    assert_eq!(count(&mut app, "declines"), 2);
    assert_eq!(count(&mut app, "leaf"), 1);
    assert_eq!(app.prompt_source(), "");
}

#[test]
fn which_key_keeps_its_height_for_any_number_of_keys() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        require("smelt.plugins.which_key")
        smelt.keymap.set("", "<F8>x", function() end, { description = "Only key" })
        for key in ("abcdefghijklmnopqrstuvwxyz"):gmatch(".") do
          smelt.keymap.set("", "<F9>" .. key, function() end, { description = "Key " .. key })
        end
        "#,
    )
    .unwrap();
    for (width, height) in [(80, 24), (140, 50), (60, 12)] {
        app.set_terminal_size(width, height);
        app.render_silent();
        let mut header_row = |key| {
            app.press(KeyCode::F(key));
            let frame = app.render_to_frame();
            let row = frame.rows.iter().position(|row| row.contains("─ keys ─"));
            app.press(KeyCode::Esc);
            row.unwrap_or_else(|| panic!("{}", frame.text()))
        };
        assert_eq!(header_row(8), header_row(9), "at {width}x{height}");
    }
}

#[test]
fn overlay_scopes_run_chords_and_pass_declined_keys_outward() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        smelt.keymap.scope("test.chords", {
          actions = { both = "Count chords", pass = "Decline the key" },
          keys = { { "", "ab", "both" }, { "", "<F8>", "pass" } },
        })
        smelt.keymap.set("", "<F8>", function() _G.global_hits = (_G.global_hits or 0) + 1 end)
        local win = smelt.win.new(smelt.buf.new({ readonly = true }), { surface = "readonly_text" })
        smelt.overlay.new({
          layout = smelt.ui.leaf(win),
          modal = true,
          scope = "test.chords",
          actions = {
            both = function() _G.chord_hits = (_G.chord_hits or 0) + 1 end,
            pass = function() return false end,
          },
        })
        win:focus()
        "#
    ));
    app.type_char('a');
    assert_eq!(
        count(&mut app, "chord_hits"),
        0,
        "a prefix waits for the rest"
    );
    app.type_char('b');
    assert_eq!(count(&mut app, "chord_hits"), 1);
    app.press(KeyCode::F(8));
    assert_eq!(
        count(&mut app, "global_hits"),
        1,
        "an action returning false should hand the key to global bindings"
    );
}

#[test]
fn a_binding_to_an_unimplemented_action_leaves_the_key_its_default() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.keymap.set("", "q", function() _G.outer = (_G.outer or 0) + 1 end)
        smelt.keymap.set("n", "q", "missing", { scope = "dialog.view" })
        smelt.dialog.new({ title = "viewer", panels = { { smelt.ui.text({ text = "read only", interactive = true }) } }, scope = "dialog.viewer" })
        "#,
    )
    .unwrap();
    app.type_char('q');
    assert!(app.state().active_modal.is_none());
    assert_eq!(count(&mut app, "outer"), 0);
}

#[test]
fn normal_mode_scope_keys_stay_out_of_text_inputs() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        smelt.keymap.scope("test.input", {
          extends = "dialog",
          actions = { hit = "Count hits" },
          keys = { { "n", "x", "hit" }, { "", "<C-y>", "hit" } },
        })
        local input = smelt.input.new({ placeholder = "type" })
        _G.input_buf = input:buf()
        smelt.dialog.new({
          panels = { { input:win() } },
          focus = input:win(),
          scope = "test.input",
          actions = { hit = function() _G.hits = (_G.hits or 0) + 1 end },
        })
        "#
    ));
    app.type_char('x');
    assert_eq!(count(&mut app, "hits"), 0, "typing x inserts it");
    assert_eq!(
        app.eval_lua::<String>("return _G.input_buf:line(1)")
            .unwrap(),
        "x"
    );
    app.press_mod(KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(count(&mut app, "hits"), 1, "every-mode keys still fire");
}

#[test]
fn keymap_run_invokes_the_focused_scope_action() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(r#"smelt.dialog.new({ title = "viewer", panels = { { smelt.ui.text({ text = "read only", interactive = true }) } }, scope = "dialog.viewer" })"#));
    app.run_lua_result(
        r#"
        assert(not smelt.prompt.is_available())
        smelt.keymap.on_action("dialog.viewer", "close", function(ctx)
          assert(ctx.action == "close" and ctx.scope == "dialog.viewer")
          return false
        end)
        assert(smelt.keymap.run("close"))
        assert(smelt.prompt.is_available())
    "#,
    )
    .unwrap();
    assert!(app.state().active_modal.is_none());
    assert!(!app
        .eval_lua::<bool>(r#"return smelt.keymap.run("close")"#)
        .unwrap());
}

#[test]
fn action_handlers_follow_remaps_and_pass_to_the_native_action() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("abc");
    app.run_lua_result(
        r#"
        local map = smelt.keymap
        map.set("i", "<F8>", "backspace", { scope = "prompt" })
        _G.calls = ""
        _G.block = map.on_action("prompt", "backspace", function(ctx)
          calls = calls .. ctx.scope .. ":" .. ctx.mode .. ":" .. ctx.action
        end)
        local once
        once = map.on_action("prompt", "backspace", function()
          calls = calls .. "first:"
          once:remove()
          return false
        end)
    "#,
    )
    .unwrap();
    app.press(KeyCode::F(8));
    assert_eq!(app.state().prompt_text, "abc");
    app.run_lua_result(
        r#"
        assert(calls == "first:prompt:i:backspace", calls)
        assert(smelt.keymap.run("backspace"))
        assert(calls == "first:prompt:i:backspaceprompt:i:backspace", calls)
        block:remove()
        assert(smelt.keymap.run("backspace"))
        assert(smelt.prompt.text() == "ab")
    "#,
    )
    .unwrap();
    app.press(KeyCode::F(8));
    assert_eq!(app.state().prompt_text, "a");
}

#[test]
fn hints_follow_user_bindings() {
    let mut app = TestApp::builder().build();
    let hint = r#"return smelt.keymap.label(smelt.keymap.key_for("resume", "delete", "i"))"#;
    assert_eq!(app.eval_lua::<String>(hint).unwrap(), "ctrl+x");
    assert!(app.run_lua(r#"smelt.keymap.set("", "x", "delete", { scope = "resume" })"#));
    assert_eq!(app.eval_lua::<String>(hint).unwrap(), "x");
    app.run_lua_result(
        r#"
        smelt.keymap.set("i", "<C-s>", "submit", { scope = "prompt" })
        assert(not smelt.keymap.key_for("prompt", "stash", "i"))
        assert(smelt.keymap.key_for("prompt", "stash", "n"))
    "#,
    )
    .unwrap();
}

fn keybindings_doc() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/docs/reference/keybindings.md")
}

/// The docs reference of every declared scope, as a collapsed block titled
/// with its name and description: its parent and a table of the keys it adds
/// to its parent, plus actions without keys.
fn scope_reference(keymaps: &crate::keymap::Keymaps) -> String {
    let mode_name = |mode: &str| match mode {
        "n" => "normal",
        "i" => "insert",
        "v" => "visual",
        "t" => "terminal",
        _ => "all",
    };
    let mut out = String::new();
    for (name, spec) in keymaps.scopes() {
        let title = match &spec.description {
            Some(desc) => format!("`{name}` - {desc}"),
            None => format!("`{name}`"),
        };
        out.push_str(&format!(
            "??? note \"{}\"\n\n",
            title.replace('"', "&quot;")
        ));
        if let Some(parent) = &spec.extends {
            out.push_str(&format!("    Extends `{parent}`.\n\n"));
        }
        let inherited: Vec<_> = spec
            .extends
            .iter()
            .flat_map(|parent| keymaps.effective(parent))
            .map(|row| (row.mode, row.chord, row.action))
            .collect();
        let mut rows: Vec<(&str, String, &str, &str)> = keymaps
            .effective(name)
            .into_iter()
            .filter(|row| !inherited.contains(&(row.mode, row.chord, row.action)))
            // Like help, leave out bindings without a description.
            .filter(|row| row.description.is_some())
            .map(|row| {
                let key = format!("`{}`", crate::keymap::label_chord_sequence(row.chord));
                let mode = mode_name(row.mode);
                (
                    row.action.unwrap_or("-"),
                    key,
                    mode,
                    row.description.unwrap_or(""),
                )
            })
            .collect();
        let effective = keymaps.effective(name);
        for action in &spec.actions {
            if !effective.iter().any(|row| row.action == Some(&action.name)) {
                rows.push((&action.name, "-".into(), "-", &action.description));
            }
        }
        rows.sort();
        out.push_str("    | Key | Mode | Action | Description |\n");
        out.push_str("    | --- | ---- | ------ | ----------- |\n");
        for (action, key, mode, desc) in rows {
            let key = key.replace('|', "\\|");
            let action = match action {
                "-" => action.to_string(),
                name => format!("`{name}`"),
            };
            out.push_str(&format!("    | {key} | {mode} | {action} | {desc} |\n"));
        }
        out.push('\n');
    }
    out.pop();
    out
}

const BEGIN: &str = "<!-- KEYMAP_SCOPES_BEGIN -->";
const END: &str = "<!-- KEYMAP_SCOPES_END -->";

/// The keybindings reference lists every bundled scope with its own default
/// keys. Run with `SMELT_UPDATE_DOCS=1` to rewrite the region.
#[test]
fn keymap_scope_reference_is_current() {
    let app = TestApp::builder().with_upgrade_plugin().build();
    let body = scope_reference(&app.tui.lua.shared().keymaps());
    let path = keybindings_doc();
    let doc = std::fs::read_to_string(&path).unwrap();
    let start = doc.find(BEGIN).expect("begin marker") + BEGIN.len();
    let end = doc.find(END).expect("end marker");
    let region = format!(
        "\n<!-- Generated by the `keymap_scope_reference_is_current` test; run it with `SMELT_UPDATE_DOCS=1` to refresh. -->\n\n{body}"
    );
    if doc[start..end] == region {
        return;
    }
    if std::env::var_os("SMELT_UPDATE_DOCS").is_some() {
        std::fs::write(&path, format!("{}{region}{}", &doc[..start], &doc[end..])).unwrap();
        return;
    }
    panic!(
        "{} is out of date; rerun this test with SMELT_UPDATE_DOCS=1",
        path.display()
    );
}

#[test]
fn scope_declarations_reject_unknown_chords_and_actions() {
    let mut app = TestApp::builder().build();
    let err = app
        .run_lua_result(
            r#"smelt.keymap.scope("test.bad", { actions = { go = "Go" }, keys = { { "", "<bogus>", "go" } } })"#,
        )
        .expect_err("an unknown chord must raise");
    assert!(err.contains("unknown chord"), "{err}");
    let err = app
        .run_lua_result(r#"smelt.keymap.scope("test.bad", { keys = { { "", "x", "missing" } } })"#)
        .expect_err("an undeclared action must raise");
    assert!(err.contains("undeclared action"), "{err}");
    let err = app
        .run_lua_result(r#"smelt.keymap.scope("test.bad", { extends = "test.nowhere" })"#)
        .expect_err("an undeclared parent must raise");
    assert!(err.contains("extends undeclared scope"), "{err}");
}

#[test]
fn lists_navigate_through_the_list_scope() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local buf = smelt.buf.new()
        buf:set_lines({ "one", "two", "three" })
        _G.list_win = smelt.win.new(buf, { kind = "list" })
        list_win:on("submit", function(ctx) _G.submitted = ctx.index end)
        smelt.overlay.new({ layout = smelt.ui.leaf(list_win), modal = true })
        list_win:focus()
        "#
    ));
    app.press(KeyCode::Down);
    app.type_char('j');
    app.press(KeyCode::Enter);
    // Submit events carry the 1-based row.
    assert_eq!(count(&mut app, "submitted"), 3);

    app.run_lua_result(
        r#"
        local map = smelt.keymap
        local custom = map.on_action('list', 'next', function()
            smelt.win.current():move_cursor(2)
        end, {fallback = true})
        assert(map.run('first') and list_win:cursor() == 1)
        assert(map.run('next') and list_win:cursor() == 3)
        custom:remove()
        assert(map.run('first') and map.run('next') and list_win:cursor() == 2)
        list_win:scope('list', { last = function() list_win:set_cursor(1) end })
        assert(map.run('last') and list_win:cursor() == 1)
    "#,
    )
    .unwrap();

    // One binding on `list` reaches every list, dialog menus included.
    assert!(app.run_lua(
        r#"
        smelt.keymap.set("", "<C-x>", "first", { scope = "list" })
        list_win:close()
        local menu = smelt.dialog.menu({ "a", "b", "c" }, {
          on_submit = function(_, choice) _G.picked = choice.index end,
        })
        smelt.dialog.new({ panels = { { menu:win() } } })
        "#
    ));
    app.render_silent();
    app.press(KeyCode::End);
    app.press_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    app.press(KeyCode::Enter);
    assert_eq!(count(&mut app, "picked"), 1);
}

/// Esc that no binding claims dismisses a modal overlay: its dismiss handler
/// runs while the overlay is open, then the overlay closes with its windows,
/// so a named window opens fresh on the next overlay.
#[test]
fn unclaimed_esc_closes_a_modal_overlay_with_its_windows() {
    let mut app = TestApp::builder().build();
    let open = r#"
        _G.body = smelt.win.new(smelt.buf.new({ readonly = true }),
          { name = "test.dismiss.body", surface = "readonly_text" })
        body:on("dismiss", function()
          _G.dismissed_open = (_G.dismissed_open or 0) + (body:content_width() and 1 or 0)
        end)
        smelt.overlay.new({ layout = smelt.ui.leaf(body), modal = true })
        body:focus()
    "#;
    assert!(app.run_lua(open));
    app.render_silent();
    let first = app.ui_probe().named_win("test.dismiss.body").unwrap();

    app.press(KeyCode::Esc);
    assert_eq!(count(&mut app, "dismissed_open"), 1);
    assert!(app.state().active_modal.is_none());
    assert!(app.ui_probe().named_win("test.dismiss.body").is_none());
    assert!(app.ui_probe().win(first).is_none());

    assert!(app.run_lua(open));
    let second = app.ui_probe().named_win("test.dismiss.body").unwrap();
    assert_ne!(second, first);
}

#[test]
fn overlay_dismiss_handler_can_consume_esc_without_replacing_its_layout() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local body = smelt.ui.text({text = 'reading', interactive = true})
        local first = true
        body:on('dismiss', function()
            if first then first = false; return true end
        end)
        smelt.overlay.new({layout = smelt.ui.leaf(body), modal = true})
        body:focus()
    "#,
    )
    .unwrap();
    app.press(KeyCode::Esc);
    assert!(app.state().active_modal.is_some());
    app.press(KeyCode::Esc);
    assert!(app.state().active_modal.is_none());
}

/// The prompt's Vim Insert mode owns Esc only while the prompt has focus; a
/// focused overlay's scope keeps its Esc binding.
#[test]
fn overlay_scope_esc_wins_over_a_vim_insert_prompt() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.type_text("draft");
    assert!(app.run_lua(
        r#"
        smelt.keymap.scope("test.esc", {
          actions = { back = "Step back" },
          keys = { { "", "<Esc>", "back" } },
        })
        local win = smelt.win.new(smelt.buf.new({ readonly = true }), { surface = "readonly_text" })
        smelt.overlay.new({
          layout = smelt.ui.leaf(win),
          modal = true,
          scope = "test.esc",
          actions = { back = function() _G.backs = (_G.backs or 0) + 1 end },
        })
        win:focus()
        "#
    ));
    app.press(KeyCode::Esc);
    assert_eq!(count(&mut app, "backs"), 1);
    assert!(
        app.state().active_modal.is_some(),
        "the binding handled Esc"
    );
}

#[test]
fn focused_decoration_window_keeps_keys_across_frames() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        _G.hits = 0
        probe = smelt.win.new(smelt.buf.new(), { name = "probe.win" })
        probe:key("x", function() _G.hits = _G.hits + 1 end)
        smelt.transcript.win:decorate({ layout = smelt.ui.leaf(probe) })
        "#,
    )
    .unwrap();
    app.settle_frame();
    app.run_lua_result("probe:focus()").unwrap();
    app.settle_frame();
    app.type_char('x');
    assert_eq!(count(&mut app, "hits"), 1);
    assert_eq!(app.state().prompt_text, "");

    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.type_char('w');
    app.settle_frame();
    app.type_char('x');
    assert_eq!(
        count(&mut app, "hits"),
        1,
        "Ctrl-W should hand focus back to the prompt"
    );
    assert_eq!(app.state().prompt_text, "x");
}

#[test]
fn slow_double_escape_is_two_single_escapes() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.press(KeyCode::Esc);
    app.feed_one(SourceEvent::Tick(501));
    app.press(KeyCode::Esc);

    assert!(app.agent_running(), "expired Esc prefix must not cancel");
}

#[test]
fn non_escape_key_breaks_pending_escape_sequence() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.press(KeyCode::Esc);
    app.type_char('x');
    app.press(KeyCode::Esc);

    assert!(
        app.agent_running(),
        "Esc, other key, Esc is not a double Esc"
    );
}

#[test]
fn enter_right_after_single_escape_submits_the_prompt() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.ensure_writer_ready();
    app.type_text("hello");

    app.press(KeyCode::Esc);
    app.press(KeyCode::Enter);

    assert_eq!(app.state().prompt_text, "");
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn a_window_gets_the_typed_keys_of_a_chord_that_matches_nothing() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.run_lua_result(
        r#"
        _G.hits, _G.closed = 0, 0
        for _, chord in ipairs({ "gy", "ggx", "dq" }) do
          smelt.keymap.set("n", chord, function() _G.hits = _G.hits + 1 end)
        end
        smelt.keymap.set("v", "rq", function() _G.hits = _G.hits + 1 end)
        smelt.keymap.set("i", "jk", function() _G.hits = _G.hits + 1 end)
        smelt.prompt.set_text("one two")
        smelt.keymap.scope("test.viewer", {
          actions = { close = "Close" }, keys = { { "n", "q", "close" } },
        })
        local buf = smelt.buf.new()
        buf:set_lines({ "a", "b", "c", "d", "e" })
        viewed = smelt.win.new(buf, { surface = "readonly_text", vim_enabled = true })
        "#,
    )
    .unwrap();
    app.press(KeyCode::Esc);
    app.type_text("0dw");
    assert_eq!(app.state().prompt_text, "two");
    app.type_text("0vrx");
    assert_eq!(app.state().prompt_text, "xwo");
    app.type_text("ija");
    assert_eq!(app.state().prompt_text, "jaxwo");

    app.run_lua_result(
        r#"
        smelt.overlay.new({
          layout = smelt.ui.leaf(viewed), modal = true, scope = "test.viewer",
          actions = { close = function() _G.closed = _G.closed + 1 end },
        })
        viewed:focus()
        "#,
    )
    .unwrap();
    app.settle_frame();
    let cursor = |app: &mut TestApp, row| {
        assert_eq!(
            app.eval_lua::<usize>("return viewed:cursor()").unwrap(),
            row
        )
    };
    app.type_text("G");
    cursor(&mut app, 5);
    app.type_text("ggj");
    cursor(&mut app, 2);
    app.type_text("3gg");
    cursor(&mut app, 3);
    app.type_text("ggq");
    cursor(&mut app, 1);
    assert_eq!(
        count(&mut app, "closed"),
        1,
        "bindings still get the key after a command"
    );

    app.run_lua_result("smelt.keymap.timeout('g', 500)")
        .unwrap();
    app.type_text("Gg");
    app.feed_one(SourceEvent::Tick(501));
    app.tui.tick_runtime();
    app.type_text("g");
    cursor(&mut app, 1);
    assert_eq!(count(&mut app, "hits"), 0);
    app.type_text("gy");
    assert_eq!(count(&mut app, "hits"), 1);
}

#[test]
fn keys_of_an_abandoned_chord_stay_out_of_the_next_window() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.press(KeyCode::Esc);
    app.run_lua_result(
        r#"
        smelt.keymap.set("n", "dq", function() end)
        smelt.prompt.set_text("one two")
        local buf = smelt.buf.new()
        buf:set_lines({ "a" })
        viewed = smelt.win.new(buf, { surface = "readonly_text", vim_enabled = true })
        viewer = smelt.overlay.new({ layout = smelt.ui.leaf(viewed), modal = true })
        viewed:focus()
        "#,
    )
    .unwrap();
    app.settle_frame();
    app.type_text("d");
    app.run_lua_result("viewer:close()").unwrap();
    app.settle_frame();
    app.type_text("0w");
    assert_eq!(app.state().prompt_text, "one two");
    app.type_text("0dw");
    assert_eq!(app.state().prompt_text, "two");
}
