use super::*;

#[test]
fn theme_spec_is_a_copy_a_plugin_can_change() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local spec = smelt.theme.spec("Catppuccin Mocha")
        assert(spec.syntax == "Catppuccin Mocha" and spec.groups.Normal)
        spec.groups.Normal.changed = true
        assert(smelt.theme.spec("catppuccin-mocha").groups.Normal.changed == nil)
        assert(require("smelt.colorschemes.catppuccin-mocha").groups.Normal.changed == nil)
        assert(not pcall(smelt.theme.spec, "no-such-scheme"))
        for _, name in ipairs({ "", false, 42 }) do
            assert(not pcall(smelt.theme.spec, name))
        end
        package.preload["smelt.colorschemes.broken"] = function()
            error("fixture load failure")
        end
        local ok, err = pcall(smelt.theme.spec, "broken")
        assert(not ok and tostring(err):find("fixture load failure", 1, true))
        package.preload["smelt.colorschemes.invalid"] = function() return {} end
        ok, err = pcall(smelt.theme.spec, "invalid")
        assert(not ok and tostring(err):find("groups table", 1, true))
        "#,
    )
    .unwrap();
}

#[test]
fn theme_apply_takes_a_name_or_a_spec_and_current_reports_it() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.theme.apply("catppuccin-latte")
        local current = smelt.theme.current()
        assert(current.name == "catppuccin-latte", tostring(current.name))
        assert(current.light == true and current.syntax == "Catppuccin Latte")

        local spec = smelt.theme.spec("Catppuccin Mocha")
        spec.name = "mine"
        smelt.theme.apply(spec)
        current = smelt.theme.current()
        assert(current.name == "mine" and current.light == false)
        assert(current.syntax == "Catppuccin Mocha")

        smelt.theme.apply({ groups = { Normal = { fg = 7 } }, light = true })
        current = smelt.theme.current()
        assert(current.name == nil and current.syntax == nil and current.light == true)

        assert(not pcall(smelt.theme.apply, "no-such-scheme"))
        "#,
    )
    .unwrap();
}

#[test]
fn repeating_a_highlight_keeps_the_render_snapshot() {
    let mut app = TestApp::builder().build();
    let set = "smelt.theme.set('Accent', { fg = 81 })";
    app.exec_lua_entry(set).unwrap();
    let snapshot = app.tui.ui.theme().clone();
    app.exec_lua_entry(set).unwrap();
    assert!(std::sync::Arc::ptr_eq(&snapshot, app.tui.ui.theme()));
}

#[test]
fn bundled_colorschemes_cover_every_syntax_theme() {
    let mut app = TestApp::builder().build();
    let listed: Vec<String> = app
        .eval_lua(
            r#"
            local syntax = {}
            for _, scheme in ipairs(smelt.theme.list()) do
                if scheme.module ~= "default" then syntax[#syntax + 1] = scheme.syntax end
            end
            return syntax
            "#,
        )
        .unwrap();
    let mut listed: Vec<&str> = listed.iter().map(String::as_str).collect();
    listed.sort_unstable();
    let mut known: Vec<&str> = smelt_transcript::content::highlight::syntax_theme_names().collect();
    known.sort_unstable();
    assert_eq!(listed, known);
}

#[test]
fn app_themes_are_isolated_across_interleaved_renders() {
    let guard = test_home_guard();
    let mut dark = TestApp::builder().build_with_test_home_guard(&guard);
    assert!(dark.run_lua("smelt.theme.apply('catppuccin-mocha')"));
    assert!(dark.run_lua(
        r#"
        smelt.extend("transcript.root", "test.replace", function(_)
            assert(smelt.theme.current().syntax == 'Catppuccin Mocha')
            local l = smelt.layout
            return l.vbox({
                l.markdown('```rust\nfn main() { println!("hello"); }\n```'),
                l.line({ { text = "printf '%s' hello", syntax = 'bash' } }),
                l.code('let answer = 42;', { lang = 'rust' }),
                l.diff({ old = 'let answer = 41;', new = 'let answer = 42;',
                    path = 'example.rs', full_file = true }),
            })
        end)
    "#
    ));
    dark.set_terminal_size(80, 24);
    dark.push_transcript_block(smelt_core::Block::Text {
        content: "```rust\nfn main() { println!(\"hello\"); }\n```".into(),
    });
    dark.start_turn(1);
    let frame = dark.render_to_frame();
    assert!(
        frame.text().contains("printf '%s' hello"),
        "{}",
        frame.text()
    );
    assert!(
        frame.text().contains("let answer = 42;"),
        "{}",
        frame.text()
    );
    let before = frame.styles_text();

    let mut light = TestApp::builder().build_without_test_home_reset(&guard);
    assert!(light.run_lua("smelt.theme.apply('catppuccin-latte')"));
    light.render_silent();
    assert!(dark.run_lua("local current = smelt.theme.current(); assert(not current.light and current.syntax == 'Catppuccin Mocha')"));
    for width in [79, 78] {
        dark.set_terminal_size(width, 24);
        dark.render_silent();
    }
    dark.set_terminal_size(80, 24);
    assert_eq!(dark.render_to_frame().styles_text(), before);
}
