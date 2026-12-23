use super::*;

#[test]
fn render_part_uses_live_composition() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 20);
    app.run_lua_result(
        r#"
        local t, l = smelt.transcript, smelt.layout
        smelt.extend("transcript.user", "test.replace", function(_, block, ctx)
            return l.row_prefix(t.render_part("user_content", block, ctx), { first = "bubble: " })
        end)
        "#,
    )
    .unwrap();
    app.push_user_block("hello");
    assert!(app.render_to_frame().text().contains("bubble: hello"));
    app.run_lua_result(
        r#"
        live_extension = smelt.extend("transcript.user_content", "test.live", function(next, block, ctx)
            return smelt.layout.row_prefix(next(block, ctx), { first = "late: " })
        end)
        "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("bubble: late: hello"));
    app.run_lua_result("live_extension:remove()").unwrap();
    assert!(app.render_to_frame().text().contains("bubble: hello"));
    app.run_lua_result(
        r#"
        local t = smelt.transcript
        smelt.extend("transcript.user_content", "test.replace", function(_) return smelt.layout.text("replacement") end)
        "#,
    ).unwrap();
    assert!(app.render_to_frame().text().contains("bubble: replacement"));
    app.run_lua_result(
        r#"
        local ok, err = pcall(smelt.transcript.render_part, "missing", {}, {})
        assert(not ok and tostring(err):find("render_part: unknown part `missing`", 1, true), tostring(err))
        "#,
    ).unwrap();
    app.assert_invariants();
}

#[test]
fn transcript_settings_reject_unknown_keys_after_table_replacement() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local settings = smelt.settings
        local function rejected(fn, key)
            local ok, err = pcall(fn)
            assert(not ok and tostring(err):find("smelt.settings.transcript." .. key .. ": unknown setting", 1, true), tostring(err))
        end
        rejected(function() settings.transcript.tool_marker = "" end, "tool_marker")
        rejected(function() return settings.transcript.typo end, "typo")
        local original = settings.transcript
        rejected(function() settings.transcript = { show_timestamps = false, typo = true } end, "typo")
        assert(settings.transcript == original and settings.transcript.show_timestamps == true)
        for _ = 1, 2 do
            local replacement = { show_timestamps = false, view = {}, limits = {} }
            settings.transcript = replacement
            assert(settings.transcript == replacement)
            settings.transcript.show_timestamps = true
            assert(settings.transcript.show_timestamps == true)
            rejected(function() settings.transcript.tool_marker = "" end, "tool_marker")
            rejected(function() replacement.typo = true end, "typo")
            settings.transcript.view.custom = "plugin-owned"
            settings.transcript.limits.custom_rows = 3
            assert(settings.transcript.view.custom == "plugin-owned")
            local paired
            for key, value in pairs(settings) do
                if key == "transcript" then paired = value end
            end
            assert(paired == replacement)
        end
        settings.transcript = {}
        settings.transcript.show_timestamps = false
        assert(settings.transcript.show_timestamps == false and settings.transcript.view == nil)
        rejected(function() settings.transcript.typo = true end, "typo")
        "#,
    ).unwrap();
}

#[test]
fn folded_group_keeps_highlighted_commands_on_one_row_after_resize() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local t = smelt.transcript
        t.groups.register({ name = "execute", default_view = "collapsed",
            selector = { kind = "tool", name = "bash" } })
        smelt.extend("transcript.group_header", "test.replace", function(_, group)
            return smelt.layout.text("commands: " .. #group.tools)
        end)
        smelt.extend("transcript.tool_preview", "shell", function(next, child, ctx)
            assert(ctx.group.group_kind == "execute")
            return next(child, ctx)
        end)
        "#,
    )
    .unwrap();
    app.start_turn(1);
    for id in ["first", "second"] {
        let command = format!("echo 'hello' {id} {}", "界".repeat(60));
        app.tool_started(
            id,
            "bash",
            std::collections::HashMap::from([("command".into(), serde_json::json!(command))]),
        );
    }
    for width in [80, 48] {
        app.set_terminal_size(width, 20);
        let frame = app.render_to_frame();
        let text = frame.text();
        let lines: Vec<_> = text.lines().collect();
        let header = lines
            .iter()
            .position(|s| s.contains("commands: 2"))
            .unwrap();
        assert_eq!(text.matches("bash echo").count(), 2, "{text}");
        for y in [header + 1, header + 2] {
            let line = lines[y].trim_end();
            assert!(line.contains('界') && line.ends_with('…'), "{text}");
            let x = line.find("echo").unwrap() as u16;
            let fg = |col| frame.style_at(col, y as u16).unwrap().fg;
            assert_ne!(fg(x), fg(x + 6), "{text}");
        }
    }
}

#[test]
fn long_command_shows_same_hidden_line_count_grouped_and_expanded() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 20);
    app.run_lua_result(
        r#"
        smelt.transcript.groups.register({ name = "execute", default_view = "collapsed",
            selector = { kind = "tool", name = "bash" } })
        "#,
    )
    .unwrap();
    app.start_turn(1);
    let script = "print('a line of the script')\n".repeat(302);
    for (id, command) in [
        ("first", "echo hello".to_string()),
        ("second", format!("cat > edit.py <<'E'\n{script}E\n\n")),
    ] {
        app.tool_started(
            id,
            "bash",
            std::collections::HashMap::from([("command".into(), serde_json::json!(command))]),
        );
    }
    let grouped = app.render_to_frame().text();
    assert!(grouped.contains("execute ×2"), "{grouped}");
    assert!(grouped.contains("+303 lines"), "{grouped}");

    app.run_lua_result(
        r#"
        smelt.transcript.groups.register({ name = "execute",
            selector = { kind = "tool", name = "no_such_tool" } })
        "#,
    )
    .unwrap();
    let standalone = app.render_to_frame().text();
    assert!(!standalone.contains("execute ×2"), "{standalone}");
    assert!(standalone.contains("+303 lines"), "{standalone}");
}

#[test]
fn unadorned_tool_headers_keep_semantic_names() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(72, 20);
    app.run_lua_result(
        r#"
        local t = smelt.transcript
        smelt.extend("transcript.tool_header", "test.replace", function(_, block, ctx)
            return t.render_part("tool_header_content", block, ctx)
        end)
    "#,
    )
    .unwrap();
    app.start_turn(1);
    let id = app.tool_started(
        "shell",
        "bash",
        std::collections::HashMap::from([("command".into(), serde_json::json!("cargo test"))]),
    );
    app.tool_finished(
        id,
        "shell",
        protocol::ToolOutcome::new("checks passed".into(), false, None),
        Some(1200),
    );
    let text = app.render_to_frame().text();
    assert!(text.contains("bash cargo test"), "{text}");
    assert!(!text.contains("* bash"), "{text}");
    app.assert_invariants();
}

#[test]
fn bubble_view_reuses_user_content_without_default_panel() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 18);
    app.run_lua_result(
        r#"
        local t, l = smelt.transcript, smelt.layout
        smelt.extend("transcript.user", "test.replace", function(_, block, ctx)
            return l.row_prefix(t.render_part("user_content", block, ctx), {
                first = "you: ", rest = "     ",
            })
        end)
    "#,
    )
    .unwrap();
    app.push_user_block("hello from the gallery");
    let text = app.render_to_frame().text();
    assert!(text.contains("you: hello from the gallery"), "{text}");
    app.assert_invariants();
}

#[test]
fn viewer_placement_preserves_commands_focus_and_scoped_work() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(100, 32);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        opens, releases = 0, 0
        ui.source('stats', 'overview', function(ctx)
            opens = opens + 1
            smelt.reg.new(function() releases = releases + 1 end)
            return ui.vbox({
                {ui.leaf(ui.text({text = 'side stats'})), height = 1},
                {ctx.next(), height = 'fill'},
            })
        end)
        floating = ui.configure('stats', { placement = 'center', width = 70 })
        side = ui.configure('stats', { placement = 'screen.right' })
        smelt.cmd.run('stats')
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("side stats"), "{frame}");
    app.set_terminal_size(110, 33);
    app.render_silent();
    app.run_lua_result(
        r#"
        assert(opens == 1 and releases == 0)
        assert(smelt.dialog.current() == nil and smelt.prompt.win:focused())
        local stats = smelt.dialog.current('stats'):leaves()[1]
        local found
        for _, row in ipairs(smelt.ui.windows()) do
            if row.win == stats then found = row end
        end
        assert(found and found.owner == 'screen' and found.target == 'stats' and found.source == 'overview')
        assert(not found.focused and found.rect.width < 40 and #found.scopes > 0)
        side:remove()
        smelt.cmd.run('stats')
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    app.render_silent();
    app.run_lua_result("assert(smelt.dialog.current():leaves()[1]:rect().width == 68)")
        .unwrap();
    app.press(KeyCode::Esc);
    app.render_silent();
    app.run_lua_result("assert(smelt.dialog.current() == nil and releases == 2)")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn embedded_viewers_share_slot_definitions_but_own_their_windows() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 32);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        ui.source('shared.footer', 'label', function() return ui.text({text = 'footer'}) end)
        local function body() return ui.text({text = 'body'}) end
        function show(name)
            return ui.show({name = name, placement = 'screen.right', panels = {
                {body, name = 'body'}, {ui.slot('shared.footer')},
            }})
        end
        a, b = show('a'), show('b')
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        r#"
        local x, y = a:leaves(), b:leaves()
        assert(#x == 2 and #y == 2 and x[2] ~= y[2])
        old, kept = x, y
        a = show('a')
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        r#"
        for i = 1, 2 do
            assert(not old[i]:buf() and a:leaves()[i]:buf())
            assert(b:leaves()[i] == kept[i])
        end
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn panel_wrappers_inherit_order_and_height_through_fallback() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 32);
    app.run_lua_result(r#"
        local ui = smelt.ui
        ui.source('screen.left', 'files', function()
            files = ui.text({text = 'files'})
            return files
        end, {order = 5, height = 'fill'})
        ui.source('screen.left', 'footer', function()
            footer = ui.text({text = 'footer'})
            return footer
        end, {order = 10})
        ui.source('screen.left', 'files', function(ctx) return ui.frame(ctx.next(), {padding = 1}) end)
        local first = ui.sources('screen.left')[1]
        assert(first.name == 'files' and first.order == 5)
        ui.source('screen.left', 'files', function() return nil end, {height = 1, order = 20})
        ui.source('screen.left', 'files', function(ctx) return ctx.next() end)
    "#).unwrap();
    app.render_silent();
    app.run_lua_result("assert(files:rect().height > 20 and files:rect().y < footer:rect().y)")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn dialog_composition_changes_chrome_without_replacing_behavior() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 20);
    app.run_lua_result(r#"
        local ui = smelt.ui
        ui.source("dialog", "frame", function(ctx)
            return ui.frame(ctx.parts.body, { border = "rounded", padding = 1, title = "custom " .. ctx.data.title })
        end)
        smelt.spawn(function()
            local win = smelt.input.new({ placeholder = "reusable body", pad_left = 0, pad_right = 0 }):win()
            dialog_result = smelt.dialog.new({
                title = "dialog", height = 8, panels = { { win } },
                on_submit = function(dialog) dialog:resolve("accepted") end,
            }):wait()
        end)
    "#).unwrap();
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("custom dialog"), "{frame}");
    assert!(frame.contains("reusable body"), "{frame}");
    assert_eq!(
        app.eval_lua::<u16>("return smelt.dialog.current():leaves()[1]:rect().height")
            .unwrap(),
        4
    );
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    assert_eq!(
        app.eval_lua::<String>("return dialog_result").unwrap(),
        "accepted"
    );
    app.assert_invariants();
}

#[test]
fn page_dialog_keeps_custom_padding_and_remapped_hints() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.run_lua_result(r#"
        local ui = smelt.ui
        smelt.keymap.set('n', 'z', 'close', {scope = 'dialog.view'})
        ui.source('dialog', 'frame', function(ctx)
            local p = ctx.parts
            return ui.vbox({{p.body, height = 'fill'}, {p.header, height = 1}, {p.footer, height = 'fit'}})
        end)
        ui.show({name = 'my.reader', placement = 'page', scope = 'dialog.view',
            title = 'reading', hints = {{action = 'close', label = 'finish'}, {'drag', 'pan'}},
            panels = {{function() return ui.text({text = 'content', pad_left = 5, interactive = true}) end}},
        })
    "#).unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.lines().any(|line| line.starts_with("     content")),
        "{frame}"
    );
    assert!(
        frame.contains("reading") && frame.contains("z finish  drag pan"),
        "{frame}"
    );
    app.press(KeyCode::Char('z'));
    app.run_lua_result("assert(smelt.dialog.current() == nil)")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn narrow_statusline_drops_middle_hints_before_mode() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(34, 12);
    app.run_lua_result(
        r#"
        smelt.ui.show({name = 'my.reader', placement = 'page', title = 'reading',
            hints = {{'enter', 'open'}, {'ctrl+w', 'all'}, {'ctrl+x', 'delete'}, {'f1', 'keys'}},
            panels = {{function() return smelt.ui.text({text = 'content'}) end}},
        })
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    let statusline = frame.lines().last().unwrap();
    assert!(statusline.contains(" read "), "{frame}");
    assert!(statusline.ends_with("enter open  f1 keys"), "{frame}");
    app.assert_invariants();
}

#[test]
fn browser_preview_tracks_selection_and_releases_its_subscription() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        smelt.messages.clear()
        smelt.messages.append('info', 'first', 'first body')
        smelt.messages.append('info', 'second', 'second body')
        smelt.ui.source('messages', 'preview', function(ctx)
            local buf = smelt.buf.new({readonly = true})
            ctx.on_select(function(item) buf:set_source('selected ' .. item.source) end)
            smelt.reg.new(function() released = true end)
            return smelt.ui.text({buf = buf})
        end)
        smelt.cmd.run('messages')
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("selected second"), "{frame}");
    app.press(KeyCode::Down);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("selected first"), "{frame}");
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    app.run_lua_result("assert(released and smelt.dialog.current() == nil)")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn process_preview_replacement_tracks_selection_without_reading_output() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.process.list = function()
            return {{id = 'one', running = true}, {id = 'two', running = true}}
        end
        smelt.process.output = function() read_output = true end
        smelt.ui.source('ps', 'preview', function(ctx)
            local buf = smelt.buf.new({readonly = true})
            ctx.on_select(function(job) buf:set_source('selected ' .. job.id) end)
            return smelt.ui.text({buf = buf})
        end)
        smelt.cmd.run('ps')
        "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    assert!(app.render_to_frame().text().contains("selected one"));
    app.press(KeyCode::Down);
    assert!(app.render_to_frame().text().contains("selected two"));
    app.run_lua_result("assert(not read_output)").unwrap();
}

#[test]
fn inspector_override_restores_the_active_tab() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local inspector = require('smelt.inspector')
        local function tab(label)
            return inspector.tab({id = 'mine', label = label, lines = function() return {label} end,
                on_show = function() assert(not visible); visible = label end,
                on_hide = function() assert(visible == label); visible = nil end})
        end
        local base = tab('base')
        inspector.toggle('mine')
        local override = tab('override')
        assert(visible == 'override')
        override:remove()
        assert(visible == 'base')
        base:remove()
        assert(not visible)
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn picker_presentation_keeps_navigation_and_original_items() {
    for placement in ["center", "prompt_docked"] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.set_terminal_size(60, 20);
        app.run_lua_result(&format!(r#"
            smelt.theme.set("CustomPicker", {{ bg = {{ 20, 40, 60 }} }})
            local ui = smelt.ui
            ui.configure("*", {{ window = {{ pad_left = 2, selection_highlight = true }} }})
            ui.configure("checks", {{ window = {{ style = "CustomPicker", selection_highlight = false }} }})
            local override = ui.configure("checks", {{ window = {{ pad_left = 4 }} }})
            local opts = ui.presentation("checks").window
            assert(opts.pad_left == 4 and opts.style == 'CustomPicker' and opts.selection_highlight == false)
            opts.style = 'Normal'
            override:remove()
            assert(ui.presentation('checks').window.pad_left == 2)
            smelt.spawn(function()
                local picker = smelt.picker.new({{
                    name = "checks", placement = "{placement}",
                    items = {{ {{ label = "alpha", id = 7 }}, {{ label = "beta", id = 9 }} }},
                }})
                styled_win = picker:win()
                picked = picker:wait()
            end)
        "#)).unwrap();
        drive_lua_tasks(&mut app);
        let frame = app.render_to_frame();
        let (x, y): (u16, u16) = app
            .eval_lua("local r = styled_win:rect(); return r.x, r.y")
            .unwrap();
        assert_eq!(
            frame.styles[y as usize][x as usize].bg,
            Some(smelt_core::style::Color::Rgb {
                r: 20,
                g: 40,
                b: 60
            })
        );
        app.run_lua_result(r#"smelt.keymap.set('', '<F6>', 'next', { scope = 'picker' })"#)
            .unwrap();
        app.press(KeyCode::F(6));
        app.press(KeyCode::Enter);
        drive_lua_tasks(&mut app);
        assert_eq!(app.eval_lua::<u32>("return picked.item.id").unwrap(), 9);
        assert!(!app.has_pickers());
        app.assert_invariants();
    }
}

#[test]
fn dialog_sources_wrap_replace_hide_and_restore_panels_per_open() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(72, 28);
    app.run_lua_result(
        r#"
        local d = smelt.dialog
        local function text(s) return smelt.ui.text({ text = s }) end
        local function open()
            return d.new({name = 'sample', panels = {
                {function() return text('original') end, name = 'first'},
                {function() return text('hidden') end, name = 'second'},
            }})
        end
        local stale = smelt.ui.source('sample', 'first', function() error('stale') end)
        local replacement = smelt.ui.source('sample', 'first', function(ctx)
            assert(ctx.name == 'sample')
            return smelt.ui.frame(ctx.next(), {border = 'rounded', title = 'wrapped'})
        end)
        stale:remove()
        local hide = smelt.ui.remove('sample', 'second')
        smelt.ui.source('sample', 'before', function() return text('before') end, {order = 5})
        smelt.ui.source('sample', 'after', function() return text('after') end)
        smelt.ui.source('sample', 'broken', function()
            failed = text('unmounted')
            error('bad source')
        end)
        smelt.ui.source('sample', 'skip', function() skipped = text('skipped'); return nil end)
        local dialog = open()
        assert(#dialog:leaves() == 3)
        assert(not failed:buf() and not skipped:buf())
        replacement:remove()
        hide:remove()
        reopen = function() dialog:close(); open() end
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("wrapped") && !frame.contains("hidden"),
        "{frame}"
    );
    assert!(frame.find("before").unwrap() < frame.find("original").unwrap());
    assert!(frame.find("original").unwrap() < frame.find("after").unwrap());
    app.run_lua_result("reopen()").unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("hidden") && !frame.contains("wrapped"),
        "{frame}"
    );
    app.press(KeyCode::Esc);
    app.assert_invariants();
}

#[test]
fn ui_inspector_lists_borrowed_parts_without_running_factories() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(100, 32);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        ui.composer('aaa', {root = {'content'}})
        ui.source('test.body', 'probe', function() ran = true end)
        smelt.cmd.run('ui')
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert!(
        frame
            .lines()
            .any(|line| line.split_whitespace().eq(["aaa", "layout"]))
            && frame.contains("content"),
        "{frame}"
    );
    app.run_lua_result("assert(not ran)").unwrap();
    app.press(KeyCode::Esc);
    app.assert_invariants();
}

#[test]
fn slot_discovery_includes_lazy_features_before_open() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(r#"
        local ui = smelt.ui
        local known = {}
        for _, slot in ipairs(ui.slots()) do known[slot.name] = slot end
        local stages = {}
        for _, stage in ipairs(ui.sources('screen')) do stages[stage.name] = stage end
        assert(stages.root and stages.body and stages.center)
        assert(known['screen.right'].destination and not known['files.preview'].destination)
        assert(known.files.structural and table.concat(known.files.options, ',') == 'height,width')
        assert(table.concat(known.model.options) == 'window')
        local files = ui.sources('files')[1]
        assert(files.name == 'root' and table.concat(files.parts, ','):find('preview'))
        assert(not pcall(ui.configure, 'diff', {placement = 'screen.right'}))
        assert(not pcall(ui.configure, 'stats', {placement = 'files.preview'}))
        assert(not pcall(ui.configure, 'model', {width = 30}))
        ui.declare('my.side', {destination = true})
        local custom = ui.declare('my.tool', {host = {'width'}})
        assert(custom == 'my.tool' and not pcall(ui.configure, custom, {height = 12}))
        ui.configure('*', {placement = 'my.side', width = 70})
        assert(ui.presentation('stats').placement == 'my.side')
        assert(ui.presentation('diff').placement == nil and ui.presentation('diff').width == 70)
        assert(ui.presentation('model').width == nil)
        for _, name in ipairs({'screen.top', 'screen.bottom', 'screen.left', 'screen.right',
                               'transcript.before', 'transcript.after', 'prompt.before', 'prompt.after',
                               'usage', 'files.preview', 'diff.sidebar',
                               'model', 'resume.preview', 'help.footer', 'skills.footer', 'mcp.footer'}) do
            assert(known[name], name)
        end
        local panels = ui.sources('usage')
        assert(panels[1].name == 'pricing' and panels[2].name == 'provider')
        assert(panels[1].builtin and not panels[1].hidden)
        local hide = ui.remove('usage', 'pricing')
        assert(ui.sources('usage')[1].hidden)
        hide:remove()
        assert(not ui.sources('usage')[1].hidden)
    "#).unwrap();
}

#[test]
fn overlay_dismissal_skips_decorations_and_notifies_once() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local body = ui.text({text = 'body', interactive = true})
        local other = ui.text({text = 'other', interactive = true})
        dismissed = 0
        local function dismiss() dismissed = dismissed + 1 end
        body:on('dismiss', dismiss)
        other:on('dismiss', dismiss)
        decorated = smelt.overlay.new({modal = true, layout = ui.vbox({
            {ui.leaf(ui.text({text = 'header'})), height = 1},
            {ui.leaf(body), height = 1}, {ui.leaf(other), height = 1},
        })})
        body:focus()
    "#,
    )
    .unwrap();
    let overlay = app.tui.ui.focused_overlay().expect("overlay is focused");
    app.tui.dismiss_overlay(overlay);
    app.run_lua_result("assert(dismissed == 1); decorated:close()")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn overlay_slots_chain_sources_and_release_only_mounted_views() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(90, 28);
    app.run_lua_result(r#"
        local ui = smelt.ui
        local builds, released = 0, 0
        local function base(ctx)
            builds = builds + 1
            smelt.reg.new(function() released = released + 1 end)
            return smelt.ui.text({text = ctx.data})
        end
        ui.declare('sample.header', {panels = {'title', 'subtitle'}})
        local slot = ui.slot('sample.header', {panels = {{base, name = 'title'}}, data = 'from host'})
        ui.source('sample.header', 'title', function(ctx)
            assert(ctx.next() == ctx.next())
            return ui.frame(ctx.next(), {title = 'wrapped title', border = 'rounded'})
        end)
        ui.source('sample.header', 'title', function(ctx) return ctx.next() end)
        local info = ui.sources('sample.header')
        assert(info[1].builtin and info[1].name == 'title' and info[1].order == 10)
        assert(info[2] and info[2].name == 'subtitle')
        assert(builds == 0)
        local opts = {anchor = 'center', width = 48, height = 6, layout = ui.vbox({
            {ui.slot('empty'), height = 6}, {slot, height = 'fit'},
        })}
        closes = 0
        opts.on_close = function() closes = closes + 1 end
        overlay = smelt.overlay.new(opts)
        assert(builds == 1 and released == 0)
        assert(not pcall(smelt.overlay.new, {layout = opts.layout, anchor = 'bad'}))
        assert(builds == 2 and released == 1)
        check = function(n) assert(released == n, tostring(released)) end
        replace = function()
            assert(overlay:set_layout(opts.layout)); check(1)
            assert(builds == 2)
        end
    "#).unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("wrapped title") && frame.contains("from host"),
        "{frame}"
    );
    app.run_lua_result("replace(); assert(closes == 0); overlay:close()")
        .unwrap();
    drive_lua_tasks(&mut app);
    app.run_lua_result("check(2); assert(closes == 1)").unwrap();
    app.assert_invariants();
}

#[test]
fn independent_slot_mounts_release_nested_work_on_external_close() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local windows, tasks = {}, {}
        ui.source('outer', 'wrapper', function() return ui.slot('inner') end)
        ui.source('inner', 'item', function()
            local win = smelt.ui.text({text = 'nested'})
            windows[#windows + 1] = win
            tasks[#tasks + 1] = smelt.spawn(function() smelt.sleep(60000) end)
            return win
        end)
        local opts = {layout = ui.slot('outer'), modal = false}
        first, second = smelt.overlay.new(opts), smelt.overlay.new(opts)
        assert(#windows == 2 and windows[1] ~= windows[2])
        windows[1]:close()
        check_nested = function()
            assert(not windows[1]:buf() and not tasks[1]:remove())
            assert(windows[2]:buf() and tasks[2]:remove())
            second:close()
        end
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    app.run_lua_result("check_nested()").unwrap();
    app.assert_invariants();
}

#[test]
fn screen_wrappers_chain_fall_back_and_leave_mounted_views_alive() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.run_lua_result(r#"
        local ui = smelt.ui
        local function frame(ctx)
            local node = ctx.next()
            assert(node == ctx.next())
            return ui.frame(node, {padding = 1})
        end
        first = ui.source('screen', 'root', frame)
        second = ui.source('screen', 'root', frame)
        ui.source('screen', 'center', frame)
        ui.source('screen', 'body', function(ctx)
            width = ctx.data.term_w
            return ctx.next()
        end)
        ui.source('screen.top', 'heading', function()
            heading = ui.text({text = 'custom heading'})
            return heading
        end)
        ui.source('transcript.after', 'tail', function() return ui.text({text = 'custom tail'}) end)
        ui.source('screen.bottom', 'footer', function() return ui.text({text = 'custom footer'}) end)
        smelt.statusline:add('extra', function() return {text = 'second row', row = 2} end)
    "#).unwrap();
    let frame = app.render_to_frame().text();
    for label in [
        "custom heading",
        "custom tail",
        "second row",
        "custom footer",
    ] {
        assert!(frame.contains(label), "{frame}");
    }
    let prompt = |app: &TestApp| app.ui_probe().split_rect(crate::app::PROMPT_WIN).unwrap();
    assert_eq!(prompt(&app).width, 94);
    app.run_lua_result(
        r#"
        original = heading
        first:remove()
        local ui = smelt.ui
        broken = ui.source('screen', 'root', function(ctx)
            ctx.next()
            leaked = ui.text({text = 'not retained'})
            error('bad wrapper')
        end)
    "#,
    )
    .unwrap();
    app.set_terminal_size(90, 30);
    app.render_silent();
    assert_eq!(prompt(&app).width, 86);
    app.run_lua_result(
        r#"
        assert(width == 90 and heading == original and not leaked:buf())
        broken:remove()
        second:remove()
        ui_bad = smelt.ui.source('screen', 'root', function()
            invalid = smelt.ui.text({text = 'allocated during layout'})
            return smelt.ui.leaf(invalid)
        end)
    "#,
    )
    .unwrap();
    app.render_silent();
    assert_eq!(prompt(&app).width, 88);
    app.run_lua_result("assert(invalid and not invalid:buf()); ui_bad:remove()")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn screen_parts_reorder_bars_and_preserve_delegated_geometry() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.run_lua_result(r#"
        local ui = smelt.ui
        smelt.statusline:clear()
        smelt.statusline:add('marker', function() return {text = 'status first'} end)
        ui.source('screen', 'center', function(ctx)
            local p = ctx.parts
            if p.dialog then return p.dialog end
            saw_prompt = p.prompt and p.transcript and true
            return ctx.next()
        end)
        ui.source('screen', 'body', function(ctx)
            inner_width = ctx.data.term_w
            return ctx.parts.center
        end)
        ui.source('screen', 'root', function(ctx)
            local p = ctx.parts
            return ui.vbox({{p.statusline, height = ctx.rows.statusline}, {p.body, height = 'fill'}, {p.headerline, height = ctx.rows.headerline}})
        end)
        ui.source('screen', 'root', function(ctx)
            return ui.frame(ctx.next(setmetatable({term_w = ctx.data.term_w - 2}, {__index = ctx.data})), {padding = 1})
        end)
    "#).unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.lines().nth(1).unwrap().contains("status first"),
        "{frame}"
    );
    app.run_lua_result("assert(saw_prompt and inner_width == 98); smelt.cmd.run('stats')")
        .unwrap();
    drive_lua_tasks(&mut app);
    assert!(app.render_to_frame().text().contains("stats"));
    app.press(KeyCode::Esc);
    app.assert_invariants();
}

#[test]
fn overlays_follow_screen_regions_through_replacement_and_resize() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local function show(target)
            return smelt.overlay.new({
                layout = ui.leaf(ui.text({ text = target })),
                anchor = 'region', target = target, attach = 'se', modal = false,
                width = '50%', height = 3,
            })
        end
        test_overlay = show('custom')
        local workspace = show('workspace')
        local corner = smelt.overlay.new({
            layout = ui.leaf(ui.text({ text = 'corner' })), modal = false,
            anchor = 'screen_at', corner = 'se', row = 2, col = 4, width = 8, height = 1,
        })
        ui.source('screen', 'root', function(ctx)
            local p = ctx.parts
            return ui.vbox({
                { p.statusline, height = 2 },
                { ui.region('custom', ui.frame(p.body, {padding = 2})), height = 'fill' },
                { p.headerline, height = 3 },
            })
        end)
        function check_regions(w, h)
            local inset = corner:rect()
            assert(inset.x == w - 12 and inset.y == h - 3)
            local outer, body = test_overlay:rect(), workspace:rect()
            assert(outer.width == w // 2 and outer.x + outer.width == w and outer.y == h - 6)
            assert(body.width == (w - 4) // 2 and body.x + body.width == w - 2 and body.y == h - 8)
        end
    "#,
    )
    .unwrap();
    for (width, height) in [(100, 30), (83, 23)] {
        app.set_terminal_size(width, height);
        app.render_silent();
        app.run_lua_result(&format!("check_regions({width}, {height})"))
            .unwrap();
    }
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        modal = smelt.overlay.new({
            layout = ui.leaf(ui.text({ text = 'decision' })), modal = true,
            anchor = 'region', target = 'custom', width = '100%', height = '100%',
        })
        duplicate = ui.source('screen', 'root', function(ctx)
            return ui.region('custom', ctx.next())
        end)
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        "assert(test_overlay:rect() == nil and modal:rect().height == 23); duplicate:remove()",
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result("check_regions(83, 23); assert(modal:rect().height == 18); modal:close()")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn structural_sources_cannot_leave_registrations_behind() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.ui.source('screen', 'body', function(ctx)
            timer = smelt.timer.every(60000, function() end)
            signal = smelt.signal.on('cwd', function() end)
            return ctx.next()
        end)
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result("assert(not timer:remove() and not signal:remove())")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn nested_screen_slots_refresh_without_remounting_the_parent() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 26);
    app.run_lua_result(r#"
        local ui = smelt.ui
        outer = ui.source('screen.top', 'container', function()
            assert(not parent)
            parent = ui.text({ text = 'parent' })
            return ui.vbox({ { ui.leaf(parent), height = 1 }, { ui.slot('details'), height = 'fit' } })
        end)
    "#).unwrap();
    assert!(app.render_to_frame().text().contains("parent"));
    app.run_lua_result(
        r#"
        inner = smelt.ui.source('details', 'child', function()
            assert(not child)
            child = smelt.ui.text({ text = 'nested child' })
            return child
        end)
    "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("nested child"));
    app.set_terminal_size(95, 25);
    assert!(app.render_to_frame().text().contains("nested child"));
    app.run_lua_result("inner:remove()").unwrap();
    assert!(!app.render_to_frame().text().contains("nested child"));
    app.run_lua_result("assert(parent:buf() and not child:buf()); outer:remove()")
        .unwrap();
    app.render_silent();
    app.run_lua_result("assert(not parent:buf())").unwrap();
    app.assert_invariants();
}

#[test]
fn rejected_screen_layout_rolls_back_slot_resources() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        view = ui.show({name = 'status', placement = 'screen.top', panels = {
            {function() return ui.text({text = 'stable'}) end},
        }})
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        stable = view:leaves()[1]
        local split = ui.split('horizontal')
        ui.source('status', 'one', function()
            failed = ui.text({text = 'failed'})
            return failed
        end)
        root = ui.source('screen', 'root', function()
            local child = split:layout(ui.slot('screen.top'), ui.leaf(smelt.transcript.win))
            return split:layout(child, ui.leaf(smelt.prompt.win))
        end)
    "#,
    )
    .unwrap();
    app.render_to_frame();
    app.run_lua_result(
        r#"
        assert(failed and not failed:buf())
        assert(#view:leaves() == 1 and view:leaves()[1] == stable and stable:buf())
        root:remove()
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn async_text_renders_errors_and_cancels_when_its_panel_is_removed() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.run_lua_result(
        r#"
        smelt.ui.source('screen.top', 'error', function()
            return smelt.ui.text({lines = function() error('report failed') end})
        end)
        pending = smelt.ui.source('screen.top', 'pending', function()
            return smelt.ui.text({lines = function()
                local guard <close> = setmetatable({}, {__close = function() released = true end})
                smelt.sleep(60000)
                return {'done'}
            end})
        end)
    "#,
    )
    .unwrap();
    app.render_silent();
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("report failed") && frame.contains("loading…"),
        "{frame}"
    );
    app.run_lua_result("assert(not released); pending:remove()")
        .unwrap();
    app.render_silent();
    app.drive_lua_tasks();
    assert!(app.eval_lua::<bool>("return released").unwrap());
    app.assert_invariants();
}

#[test]
fn screen_slots_retain_siblings_across_resize_and_release_on_removal() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 26);
    app.run_lua_result(
        r#"
        builds = 0
        local function counter(ctx)
            builds = builds + 1
            return smelt.ui.text({text = ctx.name})
        end
        right = smelt.ui.source('screen.right', 'one', counter)
        smelt.ui.source('prompt.before', 'label', function()
            label = smelt.ui.text({text = 'above prompt'})
            return label
        end)
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("screen.right") && frame.contains("above prompt"),
        "{frame}"
    );
    app.set_terminal_size(94, 25);
    app.render_to_frame();
    app.run_lua_result(
        r#"
        smelt.ui.source('screen.right', 'two', function()
            second = smelt.ui.text({text = 'more'})
            timer = smelt.timer.every(60000, function() end)
            return second
        end)
    "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("more"));
    app.run_lua_result("assert(builds == 1); hide = smelt.ui.remove('screen.right', 'two')")
        .unwrap();
    assert!(!app.render_to_frame().text().contains("more"));
    app.run_lua_result(
        "assert(not second:buf() and not timer:remove() and label:buf()); hide:remove()",
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("more"));
    app.run_lua_result(
        "smelt.ui.source('screen', 'root', function() return smelt.ui.leaf(smelt.prompt.win) end)",
    )
    .unwrap();
    app.render_to_frame();
    app.run_lua_result("assert(not label:buf() and not second:buf())")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn process_list_opens_live_output_and_returns_to_the_list() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(100, 28);
    app.run_lua_result(
        r#"
        smelt.process.list = function()
            return {
                {id = 'job42', command = 'run sample', pid = 491, running = true, elapsed_ms = 2000},
                {id = 'job43', command = 'finished', running = false, exit_code = 7},
            }
        end
        smelt.process.output = function(id)
            assert(id == 'job42', 'only the previewed job needs output')
            return {running = true, text = 'live output', elapsed_ms = 2000, pid = 491}
        end
        smelt.cmd.run('ps')
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    let list = app.render_to_frame().text();
    assert!(
        list.contains("run sample") && list.contains("live output") && list.contains("exit 7"),
        "{list}"
    );
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    let logs = app.render_to_frame().text();
    for text in ["job42", "running 2s", "pid 491", "live output"] {
        assert!(logs.contains(text), "{logs}");
    }
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    assert_eq!(app.render_to_frame().text(), list);
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    app.assert_invariants();
}

#[test]
fn process_browser_keeps_height_selection_and_scroll_across_output() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(90, 24);
    app.run_lua_result(
        r#"
        smelt.process.list = function()
            local jobs = {}
            for i = 1, 32 do jobs[i] = {id = 'job' .. i, command = 'command ' .. i, running = true} end
            return jobs
        end
        smelt.process.output = function(id) return {text = 'output for ' .. id, running = true} end
        smelt.cmd.run('ps')
        "#,
    ).unwrap();
    drive_lua_tasks(&mut app);
    let header = |app: &mut TestApp| {
        let frame = app.render_to_frame().text();
        frame
            .lines()
            .position(|line| line.contains("processes"))
            .unwrap_or_else(|| panic!("{frame}"))
    };
    let drag = |app: &mut TestApp, from, to| {
        app.mouse(Down(Left), (50, from));
        app.mouse(Drag(Left), (50, to));
        app.mouse(Up(Left), (50, to));
    };
    assert_eq!(header(&mut app), 0);
    let modal = app.state().active_modal.unwrap();
    drag(&mut app, 0, 8);
    assert_eq!(header(&mut app), 8);
    for _ in 0..20 {
        app.press(KeyCode::Down);
    }
    let list = app.render_to_frame().text();
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    assert_eq!(app.state().active_modal, Some(modal));
    assert_eq!(header(&mut app), 8);
    let logs = app.render_to_frame().text();
    assert!(logs.contains("output for job21"), "{logs}");
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    assert_eq!(app.render_to_frame().text(), list);
    app.press(KeyCode::Enter);
    drag(&mut app, 8, 0);
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    app.set_terminal_size(95, 30);
    assert_eq!(header(&mut app), 0);
    app.press(KeyCode::Esc);
    drive_lua_tasks(&mut app);
    assert!(app.state().active_modal.is_none());
    app.assert_invariants();
}

#[test]
fn browser_pages_share_placement_and_only_run_while_shown() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local placements = {}
        ui.source('dialog', 'frame', function(ctx)
            placements[#placements + 1] = ctx.data.placement
            return ctx.next()
        end)
        local function page(name)
            return {kind = 'list', panels = {{ui.text({text = name, interactive = true})}},
                on_show = function()
                    assert(active == nil)
                    active = name
                    return smelt.reg.new(function() active = nil end)
                end}
        end
        local list = page('list')
        local browser = smelt.dialog.new(list)
        assert(active == 'list' and placements[1] == 'page')
        assert(not pcall(browser.detail, browser, list))
        assert(active == 'list' and smelt.dialog.current() == browser)
        local detail = page('detail')
        detail.placement = 'center'
        browser:detail(detail)
        assert(active == 'detail' and placements[#placements] == 'page')
    "#,
    )
    .unwrap();
    app.press(KeyCode::Esc);
    app.run_lua_result("assert(active == 'list')").unwrap();
    app.press(KeyCode::Esc);
    app.run_lua_result("assert(active == nil)").unwrap();
    app.assert_invariants();
}

#[test]
fn locked_browser_keeps_its_size_and_releases_both_pages_on_host_close() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(80, 21);
    app.run_lua_result(
        r#"
        local function body(text) return smelt.ui.text({text = text, interactive = true}) end
        entries, output = body('entries'), body('output')
        browser = smelt.dialog.new({kind = 'list', height = '50%', resizable = false,
            panels = {{entries, height = 'fill'}}})
        "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result("assert(entries:rect().y == 11)")
        .unwrap();
    app.mouse(Down(Left), (15, 10));
    app.mouse(Drag(Left), (15, 3));
    app.mouse(Up(Left), (15, 3));
    app.run_lua_result("browser:detail({kind = 'view', panels = {{output, height = 'fill'}}})")
        .unwrap();
    app.render_silent();
    app.run_lua_result("assert(output:rect().y == 11)").unwrap();
    assert!(app.tui.close_active_modal());
    drive_lua_tasks(&mut app);
    app.run_lua_result(
        "assert(not entries:buf() and not output:buf() and not smelt.dialog.current())",
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn usage_and_cost_use_matching_provider_panel_with_its_own_actions() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(85, 32);
    let call = protocol::RequestUsage {
        model: "sample-model".into(),
        provider: "local".into(),
        usage: Default::default(),
        cost_usd: None,
        tokens_per_sec: None,
        background: false,
    };
    for ms in 0..2 {
        app.core_probe()
            .sessions
            .store()
            .record_usage("session", &call, ms)
            .unwrap();
    }
    app.run_lua_result(
        r#"
        smelt.model.capabilities = function()
            return {provider = 'local', provider_type = 'codex', model = 'sample-model'}
        end
        smelt.auth.managed_usage = function() default_fetch = true end
        smelt.ui.remove('usage', 'pricing')
        smelt.ui.source('usage', 'provider', function(ctx)
            if ctx.provider ~= 'local' then return end
            local buf = smelt.buf.new({readonly = true})
            local function refresh()
                smelt.spawn(function()
                    local db <close> = smelt.sqlite.smelt()
                    local rows = db:query('SELECT sum(calls) AS calls FROM usage WHERE provider = ?', {ctx.provider})
                    buf:set_source(ctx.model .. ': ' .. rows[1].calls .. ' calls')
                end)
            end
            local menu = smelt.dialog.menu({'Refresh totals'}, {on_submit = refresh})
            return smelt.ui.vbox({
                {smelt.ui.leaf(smelt.ui.text({buf = buf})), height = 'fit'},
                {smelt.ui.leaf(menu:win()), height = 'fit'},
            })
        end)
        smelt.ui.source('usage', 'provider', function(ctx)
            if ctx.provider == 'another' then return smelt.ui.text({text = 'other'}) end
        end)
    "#,
    )
    .unwrap();
    for cmd in ["/usage", "/cost"] {
        app.type_text(cmd);
        app.press(KeyCode::Enter);
        drive_lua_tasks(&mut app);
        let frame = app.render_to_frame().text();
        assert!(
            frame.contains("Refresh totals") && !frame.contains("Refresh usage"),
            "{frame}"
        );
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("sample-model: 2 calls"), "{frame}");
        app.run_lua_result("assert(not default_fetch)").unwrap();
        assert!(!frame.contains("cost $"), "{frame}");
        app.press(KeyCode::Esc);
        drive_lua_tasks(&mut app);
        app.assert_invariants();
    }
}

#[test]
fn picker_source_tracks_selection_filter_resize_and_close() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(64, 24);
    app.run_lua_result(r#"
        smelt.ui.source('picker', 'root', function(ctx)
            assert(ctx.data.name == 'sample')
            return smelt.ui.hbox({
                {ctx.parts.list, width = 'fill'},
                {ctx.parts.header, width = '40%'},
            })
        end)
        smelt.ui.source('sample', 'details', function(ctx)
            controller = ctx.data
            local buf = smelt.buf.new({readonly = true})
            ctx.on_select(function(item) buf:set_source('selected: ' .. (item or 'none')) end)
            local win = smelt.ui.text({buf = buf})
            win:on('close', function() details_closed = true end)
            return win
        end)
        smelt.spawn(function()
            picked = smelt.picker.new({name = 'sample', placement = 'prompt_docked', items = {'alpha', 'beta'}}):wait()
        end)
    "#).unwrap();
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("selected: alpha"), "{frame}");
    app.run_lua_result("assert(controller:selected() == 'alpha' and controller:win():rect().width < 50); controller:move(1)")
        .unwrap();
    app.set_terminal_size(48, 16);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("selected: beta"), "{frame}");
    app.type_text("alph");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("selected: alpha"), "{frame}");
    app.run_lua_result("controller:submit()").unwrap();
    drive_lua_tasks(&mut app);
    assert!(app
        .eval_lua::<bool>("return details_closed and picked.item == 'alpha'")
        .unwrap());
    app.assert_invariants();
}

#[test]
fn invalid_dialog_composition_keeps_existing_modal_and_caller_windows() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        parent_input = smelt.input.new({ placeholder = "parent" }):win()
        parent = smelt.dialog.new({ panels = { { parent_input } } })
        local bad = smelt.ui.source('dialog', 'frame', function() return smelt.ui.vbox({}) end)
        child_input = smelt.input.new({ placeholder = "child" }):win()
        smelt.ui.source('child', 'extra', function()
            extra = smelt.ui.text({text = 'extra'})
            return extra
        end)
        local ok, err = pcall(smelt.dialog.new, { name = 'child', panels = { { child_input } } })
        assert(not ok and tostring(err):find("retain every body window", 1, true))
        assert(extra:buf() == nil)
        assert(smelt.dialog.current() == parent)
        assert(child_input:buf() ~= nil)
        child_input:close()
        bad:remove()
    "#,
    )
    .unwrap();
    app.press(KeyCode::Esc);
    assert!(app
        .eval_lua::<bool>("return smelt.dialog.current() == nil")
        .unwrap());
    app.assert_invariants();
}

#[test]
fn invalid_dialog_focus_does_not_mount_partial_modal() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        local parent_input = smelt.input.new({ placeholder = "parent" }):win()
        local parent = smelt.dialog.new({ panels = { { parent_input } } })
        local input = smelt.input.new({ placeholder = "child" }):win()
        local outside = smelt.input.new({ placeholder = "outside" }):win()
        local ok, err = pcall(smelt.dialog.new, { panels = { { input } }, focus = outside })
        assert(not ok and tostring(err):find("focus", 1, true))
        assert(smelt.dialog.current() == parent)
        assert(input:buf() ~= nil and outside:buf() ~= nil)
        input:close()
        outside:close()
        parent:close()
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn composed_dialog_owns_extra_windows_without_changing_focus_or_submit() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        smelt.ui.source('header', 'extra', function()
            extra = smelt.ui.text({ text = "extra header", surface = "inert" })
            return extra
        end)
        smelt.ui.source('dialog', 'frame', function(ctx)
            return smelt.ui.vbox({
                { smelt.ui.slot('header'), height = 1 },
                { ctx.parts.body, height = "fill" },
            })
        end)
        input = smelt.input.new({ placeholder = "body" }):win()
        smelt.dialog.new({
            panels = { { input } }, focus = input, height = 5,
            on_submit = function(dialog) dialog:close() end,
        })
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        r#"
        assert(#smelt.dialog.current():leaves() == 2)
        assert(smelt.dialog.current():focused() == input)
        assert(extra:buf() ~= nil and input:buf() ~= nil)
    "#,
    )
    .unwrap();
    app.press(KeyCode::Enter);
    app.run_lua_result(
        r#"
        assert(smelt.dialog.current() == nil)
        assert(extra:buf() == nil and input:buf() == nil)
    "#,
    )
    .unwrap();
    app.assert_invariants();
}

#[test]
fn centered_modal_reuses_dialog_chrome_and_action_behavior() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(64, 20);
    app.run_lua_result(
        r#"
        smelt.ui.source('dialog', 'frame', function(ctx)
            return smelt.ui.frame(ctx.parts.body, { border = "rounded", title = "custom centered" })
        end)
        require("smelt.modal").open({
            lines = { "shared modal body" },
            actions = { { label = "accept", value = "yes" } },
            on_submit = function(value) modal_result = value end,
        })
    "#,
    )
    .unwrap();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("custom centered"), "{frame}");
    assert!(frame.contains("shared modal body"), "{frame}");
    app.press(KeyCode::Enter);
    assert_eq!(
        app.eval_lua::<String>("return modal_result").unwrap(),
        "yes"
    );
    app.assert_invariants();
}

#[test]
fn win95_close_button_requests_quit() {
    use crossterm::event::{MouseButton, MouseEventKind};

    fn click(app: &mut TestApp, button: MouseButton, column: u16) {
        app.mouse(MouseEventKind::Down(button), (column, 0));
        app.mouse(MouseEventKind::Up(button), (column, 0));
    }

    for width in [80, 24] {
        for offset in 0..3 {
            let mut app = TestApp::builder().with_vim(false).build();
            app.set_terminal_size(80, 20);
            app.run_lua_result(include_str!("../../../../../docs/shots/gallery/win95.lua"))
                .unwrap();
            app.set_terminal_size(width, 20);
            let frame = app.render_to_frame().text();
            assert!(
                frame.lines().next().unwrap().contains(" _   □   ×"),
                "{frame}"
            );

            click(&mut app, MouseButton::Left, width - 7);
            assert!(!app.state().pending_quit, "maximize must not quit");
            click(&mut app, MouseButton::Left, width - 11);
            assert!(!app.state().pending_quit, "minimize must not quit");
            click(&mut app, MouseButton::Right, width - 3);
            assert!(!app.state().pending_quit, "right click must not quit");
            click(&mut app, MouseButton::Left, width - 4 + offset);
            assert!(app.state().pending_quit, "close button must quit");
            app.assert_invariants();
        }
    }
}

#[test]
#[ignore = "set SMELT_GALLERY_DIR to independently maintained gallery sources"]
fn gallery_api_consumers() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("SMELT_GALLERY_DIR").expect("set SMELT_GALLERY_DIR"),
    );
    for name in [
        "panels", "timeline", "bubbles", "mono", "c64", "light", "win95",
    ] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.set_terminal_size(80, 30);
        app.animate_with_virtual_clock();
        if matches!(name, "panels" | "timeline") {
            // Supply the marker-free policy through configuration; the gallery source stays unchanged.
            app.run_lua_result(
                r#"
                local t = smelt.transcript
                smelt.extend("transcript.tool_header", "test.replace", function(_, block, ctx)
            return t.render_part("tool_header_content", block, ctx)
        end)
            "#,
            )
            .unwrap();
        }
        let path = dir.join(format!("{name}.lua"));
        let source = std::fs::read_to_string(&path).unwrap();
        app.run_lua_result(&source)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        app.push_user_block("check gallery composition");
        app.start_turn(1);
        let id = app.tool_started(
            "shell",
            "bash",
            std::collections::HashMap::from([("command".into(), serde_json::json!("cargo test"))]),
        );
        app.tool_finished(
            id,
            "shell",
            protocol::ToolOutcome::new("checks passed".into(), false, None),
            Some(1200),
        );
        for pattern in ["alpha", "beta"] {
            let id = app.tool_started(
                pattern,
                "grep",
                std::collections::HashMap::from([("pattern".into(), serde_json::json!(pattern))]),
            );
            app.tool_finished(
                id,
                pattern,
                protocol::ToolOutcome::new("no matches".into(), false, None),
                Some(10),
            );
        }
        app.advance_animation(240);
        let text = app.render_to_frame().text();
        assert!(text.contains("bash cargo test"), "{name}: {text}");
        if matches!(name, "panels" | "timeline") {
            assert!(!text.contains("* bash"), "{name}: {text}");
            assert!(text.contains("explore"), "{name}: {text}");
        }
        if name == "mono" {
            app.run_lua_result("smelt.cmd.run('mono', {'amber'})")
                .unwrap();
            app.render_silent();
        }
        let errors: Vec<_> = app
            .tui
            .lua
            .core_shared()
            .session
            .messages
            .lock()
            .unwrap()
            .entries()
            .iter()
            .filter(|entry| entry.kind == smelt_core::messages::MessageKind::Error)
            .map(|entry| entry.full.clone())
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:?}");
        app.assert_invariants();
    }
}

#[test]
fn tool_turns_extend_the_row_index_without_rebuilding_it() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    smelt_perf::perf::set_enabled(true);
    for turn in 1..=4u64 {
        smelt_perf::perf::clear();
        app.push_user_block(&format!("turn {turn} prompt"));
        app.start_turn(turn);
        for step in 0..3 {
            app.engine_event(protocol::EngineEvent::Turn(
                protocol::TurnEvent::TextDelta {
                    delta: "checking the fixture ".into(),
                },
            ));
            app.render_silent();
            let call = format!("call-{turn}-{step}");
            let id = app.tool_started(
                call.clone(),
                "bash",
                std::collections::HashMap::from([("command".into(), serde_json::json!("cat"))]),
            );
            app.render_silent();
            app.tool_finished(
                id,
                call,
                protocol::ToolOutcome::new("fixture output\n".repeat(8), false, None),
                Some(10),
            );
            app.render_silent();
        }
        app.engine_event(protocol::EngineEvent::Turn(
            protocol::TurnEvent::TextDelta {
                delta: "done".into(),
            },
        ));
        app.finish_turn();
        app.render_silent();
        let rebuilds = smelt_perf::perf::snapshot()
            .durations
            .iter()
            .find(|row| row.label == "transcript:prepare_row_index:rebuild_index")
            .map_or(0, |row| row.count);
        if turn > 1 {
            assert_eq!(rebuilds, 0, "turn {turn} rebuilt the whole row index");
        }
    }
    smelt_perf::perf::set_enabled(false);
}

#[test]
fn transcript_cache_budget_follows_the_viewport_until_pinned() {
    let budget = |app: &TestApp| {
        app.tui
            .conversation
            .transcript()
            .memory_snapshot()
            .rendered_budget_bytes
    };
    let mut app = TestApp::builder().build();
    app.push_user_block("prompt");
    app.set_terminal_size(80, 24);
    app.render_silent();
    let small = budget(&app);
    app.set_terminal_size(160, 40);
    app.render_silent();
    let large = budget(&app);
    assert!(large > small);
    let default = crate::app::transcript::TranscriptMemoryBudget::default();
    assert!(large < default.rendered_rows, "{large:?}");

    let pinned = crate::app::transcript::TranscriptMemoryBudget {
        record_window: 2 << 20,
        rendered_rows: 5 << 20,
    };
    app.tui
        .conversation
        .transcript_mut()
        .set_memory_budget(pinned);
    app.set_terminal_size(100, 30);
    app.render_silent();
    assert_eq!(budget(&app), 5 << 20);
}
