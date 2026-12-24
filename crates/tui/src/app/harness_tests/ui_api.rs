use super::*;

#[test]
fn moved_bar_source_updates_without_original_bar() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(80, 20);
    assert!(app.run_lua(
        r#"
        smelt.prompt.bottom:configure({ layout = "strip" })
        smelt.prompt.bottom:add("cursor", smelt.statusline:builtin("cursor"))
        smelt.statusline:clear()
        smelt.statusline:configure({ visible = false })
        "#,
    ));
    app.render_silent();
    app.type_text("abc");
    let frame = app.render_to_frame();
    assert!(frame.text().contains("1:4"), "{}", frame.text());
    app.type_text("def");
    let frame = app.render_to_frame();
    assert!(frame.text().contains("1:7"), "{}", frame.text());
}

#[test]
fn shared_source_signals_invalidate_each_bar_once() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      smelt.signal.new('bar.shared', 0)
      local bar = smelt.statusline
      bar:clear()
      __shared_a = bar:add('a', {
        signals = { { 'bar.shared', function(v) return v // 10 end } },
        render = function() return { text = 'a' } end,
      })
      __shared_b = bar:add('b', {
        signals = { { 'bar.shared', function(v) return v // 100 end } },
        render = function() return { text = 'b' } end,
      })
      local invalidate = bar.invalidate
      __invalidations = 0
      bar.invalidate = function(self)
        __invalidations = __invalidations + 1
        return invalidate(self)
      end
    "#,
    )
    .expect("attach sources sharing a signal");
    app.render_silent();
    for (value, expected) in [(1, 0), (10, 1), (100, 1)] {
        assert!(app.run_lua(&format!(
            "__invalidations = 0; smelt.signal.set('bar.shared', {value})"
        )));
        app.render_silent();
        assert_eq!(
            app.eval_lua::<u32>("return __invalidations").unwrap(),
            expected
        );
    }
    assert!(app
        .run_lua("__shared_a:remove(); __invalidations = 0; smelt.signal.set('bar.shared', 110)"));
    app.render_silent();
    assert_eq!(app.eval_lua::<u32>("return __invalidations").unwrap(), 0);
    assert!(app
        .run_lua("__shared_b:remove(); __invalidations = 0; smelt.signal.set('bar.shared', 200)"));
    app.render_silent();
    assert_eq!(app.eval_lua::<u32>("return __invalidations").unwrap(), 0);
}

#[test]
fn failing_signal_projection_does_not_block_other_sources() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(r#"
      local bar = smelt.statusline
      bar:clear()
      smelt.signal.new('bar.projection.failure', 0)
      bar:add('broken', {
        signals = { { 'bar.projection.failure', function() error('bad projection') end } },
        render = function() return { text = 'broken' } end,
      })
      bar:add('live', {
        signals = { { 'bar.projection.failure', function(v) return v end } },
        render = function() return { text = 'live ' .. smelt.signal.get('bar.projection.failure') } end,
      })
    "#).expect("attach independent projections to shared signal");
    assert!(app.render_to_frame().text().contains("live 0"));
    assert!(app.run_lua("smelt.signal.set('bar.projection.failure', 1)"));
    assert!(app.render_to_frame().text().contains("live 1"));
}

#[test]
fn shared_source_subscriptions_outlive_their_first_factory() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(r#"
      local bar = smelt.statusline
      bar:clear()
      smelt.signal.new('bar.scoped.shared', 0)
      bar:set_view(function()
        bar:add('scoped', { signals = { 'bar.scoped.shared' }, render = function() return { text = 'temporary' } end })
        return smelt.ui.vbox({})
      end)
      bar:add('persistent', {
        signals = { 'bar.scoped.shared' },
        render = function() return { text = 'persistent ' .. smelt.signal.get('bar.scoped.shared') } end,
      })
      bar:set_view(nil)
      assert(#bar.sources == 1 and bar.sources[1].name == 'persistent')
    "#).expect("share subscription across factory and persistent sources");
    assert!(app.render_to_frame().text().contains("persistent 0"));
    assert!(app.run_lua("smelt.signal.set('bar.scoped.shared', 1)"));
    assert!(app.render_to_frame().text().contains("persistent 1"));
}

#[test]
fn owned_layout_cleanup_preserves_existing_resources() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      __existing = smelt.win.new(smelt.buf.new(), { surface = "inert" })
      __existing_paint = smelt.paint.new(function() end)
    "#,
    )
    .expect("create unrelated resources");
    let buffers = app.tui.ui.iter_bufs().count();
    app.exec_lua_entry(
        r#"
      local ui = smelt.ui
      smelt.statusline:set_view(function(ctx)
        assert(ctx.state ~= nil)
        __owned = smelt.win.new(smelt.buf.new(), { surface = "inert" })
        __owned_paint = smelt.paint.new(function() end)
        return ui.hbox({ { ui.leaf(__owned) }, { ui.leaf(__owned_paint) } })
      end)
      assert(#ui.leaves(smelt.statusline:node()) == 2)
      smelt.statusline:set_view(nil)
      assert(__owned:buf() == nil and not __owned_paint:invalidate())
      assert(__existing:buf() ~= nil and __existing_paint:invalidate())
    "#,
    )
    .expect("release only owned resources");
    assert_eq!(app.tui.ui.iter_bufs().count(), buffers);
}

#[test]
fn layout_owners_do_not_retain_existing_registry_capacity() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    app.render_silent();
    app.exec_lua_entry(
        r#"
      for i = 1, 4096 do smelt.buf.new({ name = "capacity.probe." .. i }) end
      __empty_bars = {}
      for i = 1, 32 do __empty_bars[i] = smelt.bar.new({ name = "capacity.bar." .. i }) end
    "#,
    )
    .expect("create unrelated buffers");
    assert!(app.tui.ui.iter_bufs().count() >= 4096);
    app.tui.lua.lua().gc_collect().unwrap();
    let before = smelt_perf::alloc::snapshot().current_bytes;
    app.exec_lua_entry(
        r#"
      for _, bar in ipairs(__empty_bars) do
        bar:set_view(function() return smelt.ui.vbox({}) end)
      end
    "#,
    )
    .expect("build empty owned layouts");
    app.tui.lua.lua().gc_collect().unwrap();
    let retained = smelt_perf::alloc::snapshot()
        .current_bytes
        .saturating_sub(before);
    assert!(
        retained < 256 * 1024,
        "empty layout owners retained {retained} bytes"
    );
    assert!(app.run_lua("for _, bar in ipairs(__empty_bars) do bar:set_view(nil) end"));
}

#[test]
fn window_configuration_is_atomic_and_rejects_typos() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local win = smelt.prompt.win
        local function rejects(opts)
          local ok, err = pcall(function() win:configure(opts) end)
          assert(not ok, "invalid window configuration accepted")
          assert(tostring(err):find("win"), tostring(err))
        end
        rejects({ pad_left = 4, prefix = { first = 42 } })
        rejects({ pad_lefft = 4 })
        rejects({ surface = "edtiable_text" })
        rejects({ wrap = "yes" })
        rejects({ resize = "prompt" })
        "#,
    ));
    assert_eq!(
        app.tui
            .ui
            .win(crate::app::PROMPT_WIN)
            .unwrap()
            .config()
            .gutters
            .pad_left,
        1
    );
}

#[test]
fn window_options_are_read_once_before_host_mutation() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      local reads = 0
      smelt.prompt.win:configure(setmetatable({}, { __index = function(_, key)
        if key == "wrap" then
          reads = reads + 1
          return reads ~= 1
        end
      end }))
      assert(reads == 1, "window option read " .. reads .. " times")
    "#,
    )
    .expect("parse window options once");
    assert!(!app.tui.ui.win(crate::app::PROMPT_WIN).unwrap().wrap());
}

#[test]
fn removing_a_bar_replacement_restores_its_predecessors_signals() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
        local bar = smelt.statusline
        bar:clear()
        smelt.signal.new('restore.value', 1)
        bar:add('item', { signals = {'restore.value'}, render = function()
            return { text = 'original ' .. smelt.signal.get('restore.value') }
        end })
        replacement = bar:add('item', function() return { text = 'replacement' } end)
    "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("replacement"));
    app.run_lua_result("replacement:remove()").unwrap();
    assert!(app.render_to_frame().text().contains("original 1"));
    app.run_lua_result("smelt.signal.set('restore.value', 2)")
        .unwrap();
    assert!(app.render_to_frame().text().contains("original 2"));
}

#[test]
fn source_subscriptions_follow_registration_lifetime() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
      smelt.signal.new("test:source", 0)
      smelt.signal.new("test:unused", 0)
      smelt.statusline:clear()
      __calls = 0
      __old = smelt.statusline:add("value", {
        signals = { "test:unused" }, render = function() error("replaced source ran") end,
      })
      __current = smelt.statusline:add("value", {
        signals = { { "test:source", function(v) return v // 10 end } },
        render = function() __calls = __calls + 1; return { text = "live source" } end,
      })
      __old:remove()
      for _, invalid in ipairs({ 42, false }) do
        assert(not pcall(function()
          smelt.statusline:add("value", {
            signals = { "test:unused", { "test:source", invalid } },
            render = function() error("rejected source ran") end,
          })
        end))
      end
    "#
    ));
    app.render_silent();
    let calls = app.eval_lua::<u32>("return __calls").unwrap();
    assert!(calls > 0);
    assert!(
        app.run_lua(r#"smelt.signal.set("test:source", 1); smelt.signal.set("test:unused", 1)"#)
    );
    app.render_silent();
    assert_eq!(app.eval_lua::<u32>("return __calls").unwrap(), calls);
    assert!(app.run_lua(r#"smelt.signal.set("test:source", 10)"#));
    app.render_silent();
    assert!(app.eval_lua::<u32>("return __calls").unwrap() > calls);
    assert!(app.run_lua(r#"__current:remove(); smelt.signal.set("test:source", 20)"#));
    assert!(!app.render_to_frame().text().contains("live source"));
}

#[test]
fn shared_styles_work_across_ui_surfaces() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(r##"
      local style = { hl_group = "Comment", fg = "#123456", bold = true, underline = true }
      local buf = smelt.buf.new()
      buf:set_lines({ "mark" })
      buf:mark(1, 1, 0, { end_col = 4, style = style })
      buf:set_lines({ { { text = "styled", style = style } } })
      local win = smelt.win.new(buf, { scrollbar = false, style = style, prefix = { first = "> ", style = style } })
      smelt.statusline:clear()
      smelt.statusline:add("style", function() return { text = "bar", style = style } end)
      local p = smelt.paint.new(function(s)
        s:put_str(0, 0, "paint", style)
        s:map(function() return { style = { italic = true } } end)
      end)
      local ui = smelt.ui
      smelt.overlay.new({ anchor = "center", modal = false, width = 20, height = 5,
        title = { { text = " title ", style = style } },
        layout = ui.vbox({ { height = 1, ui.leaf(win) }, { height = 1, ui.leaf(p) } }),
      })
      for _, bad in ipairs({ { boldd = true }, { bold = "yes" }, { hl_group = "MissingStyle" } }) do
        assert(not pcall(smelt.style.resolve, bad))
      end
      assert(not pcall(smelt.theme.rgb, "#🦀ab"))
    "##).expect("shared style script");
    let frame = app.render_to_frame();
    for text in ["styled", "paint", "bar", "title"] {
        let (y, row) = frame
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.contains(text))
            .unwrap_or_else(|| panic!("missing {text}: {}", frame.text()));
        let x = row[..row.find(text).unwrap()].chars().count();
        let style = frame.styles[y][x];
        assert_eq!(
            style.fg,
            Some(smelt_core::style::Color::Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            })
        );
        assert!(style.bold && style.underline, "{text}: {style:?}");
        if text == "paint" {
            assert!(style.italic);
        }
    }
}

#[test]
fn expired_paint_slice_cannot_alias_another_callback() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
      smelt.paint.frame(function(s) __expired = s end)
      smelt.paint.frame(function(s)
        __expired_ok = pcall(function() __expired:set(0, 0, "X") end)
        s:put_str(0, 0, "live")
      end)
    "#
    ));
    let frame = app.render_to_frame();
    assert!(frame.rows[0].starts_with("live"));
    assert!(!app.eval_lua::<bool>("return __expired_ok").unwrap());
}

#[test]
fn frame_title_span_id_presses_the_framed_window() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    assert!(app.run_lua(
        r#"
      local win = smelt.win.new(smelt.buf.new(), { surface = "inert" })
      win:on("press", function(event) __pressed = event.title end)
      smelt.overlay.new({
        anchor = "screen_at", corner = "nw", row = 2, col = 2, width = 30, height = 5,
        border = "none", modal = false,
        layout = smelt.ui.frame(smelt.ui.leaf(win), {
          border = "single",
          title = { { text = " body " }, { text = "[close]", id = "close" } },
        }),
      })
    "#
    ));
    let frame = app.render_to_frame().text();
    let (row, line) = frame
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("[close]"))
        .expect("framed title");
    let column = line[..line.find("[close]").unwrap()].chars().count() as u16 + 1;
    use crossterm::event::{MouseButton, MouseEventKind};
    app.mouse(
        MouseEventKind::Down(MouseButton::Left),
        (column, row as u16),
    );
    app.mouse(MouseEventKind::Up(MouseButton::Left), (column, row as u16));
    assert_eq!(
        app.eval_lua::<Option<String>>("return __pressed")
            .unwrap()
            .as_deref(),
        Some("close")
    );
}

#[test]
fn replacement_bar_view_measures_its_own_chrome() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    assert!(app.run_lua(
        r#"
      local ui = smelt.ui
      smelt.statusline:set_view(function()
        local p = smelt.paint.new(function(s) s:put_str(0, 0, "measured view") end)
        return ui.frame(ui.leaf(p, { size = { 20, 2 } }), { border = "single", padding = 1 })
      end)
      assert(smelt.statusline:rows() == 6)
    "#
    ));
    assert!(app.render_to_frame().text().contains("measured view"));
    assert!(app.run_lua("smelt.statusline:set_view(nil)"));
    app.render_silent();
    assert_eq!(
        app.eval_lua::<u16>("return smelt.statusline:rows()")
            .unwrap(),
        1
    );
}

#[test]
fn source_presentation_does_not_mutate_reused_items() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
      __item = { text = "placed", align_right = true, row = -1 }
      smelt.statusline:clear()
      smelt.statusline:add("placed", function() return __item end, { align_right = false, row = 1 })
    "#
    ));
    let frame = app.render_to_frame();
    assert!(frame.rows.last().unwrap().starts_with("placed"));
    assert!(app
        .eval_lua::<bool>("return __item.align_right and __item.row == -1")
        .unwrap());
}

#[test]
fn width_dependent_bar_height_is_correct_on_the_first_frame() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    assert!(app.run_lua(
        r#"
      smelt.statusline:clear()
      smelt.statusline:add("responsive", function(ctx)
        if ctx.width < 60 then
          return { { text = "responsive first", row = 1 }, { text = "responsive second", row = 2 } }
        end
        return { text = "wide bar" }
      end)
    "#
    ));
    assert!(app.render_to_frame().text().contains("wide bar"));
    assert!(app.run_lua(
        r#"
      local ui = smelt.ui
      local side = smelt.win.new(smelt.buf.new(), { surface = "inert" })
      __views = {}
      smelt.transcript.watch_view(function(view) __views[#__views + 1] = view.viewport.height end)
      ui.source('screen', 'root', function(ctx)
        return ui.hbox({ { width = "fill", ctx.next() }, { width = 30, ui.leaf(side) } })
      end)
    "#
    ));
    let frame = app.render_to_frame();
    assert!(
        frame.rows[22].contains("responsive first"),
        "{}",
        frame.text()
    );
    assert!(
        frame.rows[23].contains("responsive second"),
        "{}",
        frame.text()
    );
    assert_eq!(app.eval_lua::<Vec<u16>>("return __views").unwrap().len(), 1);
    app.set_terminal_size(100, 24);
    let frame = app.render_to_frame();
    assert!(frame.rows[23].contains("wide bar"), "{}", frame.text());
    assert!(!frame.text().contains("responsive second"));
}

#[test]
fn non_converging_layout_is_bounded_and_reported() {
    let mut app = TestApp::builder().build();
    app.render_silent();
    app.exec_lua_entry(
        r#"
      __passes, __view_calls = 0, 0
      smelt.transcript.watch_view(function() __view_calls = __view_calls + 1 end)
      smelt.ui.source('screen', 'root', function(ctx)
        __passes = __passes + 1
        smelt.ui.invalidate()
        return ctx.next()
      end)
    "#,
    )
    .expect("install invalidating composer");
    app.render_silent();
    let passes = app.eval_lua::<u32>("return __passes").unwrap();
    assert!(
        (2..=16).contains(&passes),
        "unbounded layout passes: {passes}"
    );
    assert_eq!(app.eval_lua::<u32>("return __view_calls").unwrap(), 1);
    assert!(app
        .eval_lua::<bool>(
            r#"
      for _, message in ipairs(smelt.messages.list()) do
        if message.full:find("layout did not settle") then return true end
      end
      return false
    "#
        )
        .unwrap());
    assert!(!app.tui.lua.shared().layout_refresh_pending());
}

#[test]
fn view_observer_layout_changes_wait_for_the_next_frame() {
    let mut app = TestApp::builder().build();
    app.render_silent();
    app.exec_lua_entry(
        r#"
      __view_calls = 0
      smelt.transcript.watch_view(function(view)
        __view_calls = __view_calls + 1
        __view_height = view.viewport.height
        if __view_calls == 1 then
          smelt.statusline:add("late", function() return { text = "observer row", row = 2 } end)
        end
      end)
    "#,
    )
    .expect("install layout observer");
    app.render_silent();
    let first = app.eval_lua::<u16>("return __view_height").unwrap();
    assert_eq!(app.tui.layout.transcript.height, first);
    assert_eq!(app.eval_lua::<u32>("return __view_calls").unwrap(), 1);
    assert!(app.tui.lua.shared().layout_refresh_pending());
    let frame = app.render_to_frame();
    assert!(frame.text().contains("observer row"), "{}", frame.text());
    assert_eq!(app.tui.layout.transcript.height, first - 1);
    assert_eq!(app.eval_lua::<u32>("return __view_calls").unwrap(), 2);
}

#[test]
fn labels_and_sources_do_not_enable_paint_or_frame_tracking() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
      smelt.statusline:add("plain", function() return { text = "plain" } end)
      smelt.transcript.pills.bottom:add("label", function() return { text = "latest" } end)
      smelt.transcript.pills.bottom:configure({ style = "Comment" })
    "#
    ));
    app.render_silent();
    assert!(app.paint_registry_probe().all_ids().next().is_none());
    assert!(!app.paint_registry_probe().tracks_pointer());
    assert!(app.tui.scheduled_frame_delay().is_none());
}

#[test]
fn restored_bar_view_renders_current_source_content() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
      smelt.statusline:clear()
      __label = "before replacement"
      smelt.statusline:add("label", function() return { text = __label } end)
    "#
    ));
    assert!(app.render_to_frame().text().contains("before replacement"));
    assert!(app.run_lua(
        r#"
      local ui = smelt.ui
      smelt.statusline:set_view(function()
        local p = smelt.paint.new(function(s) s:put_str(0, 0, "custom view") end)
        return ui.leaf(p, { size = { 0, 1 } })
      end)
      __label = "after replacement"
    "#
    ));
    assert!(app.render_to_frame().text().contains("custom view"));
    assert!(app.run_lua("smelt.statusline:set_view(nil)"));
    let frame = app.render_to_frame();
    assert!(
        frame.text().contains("after replacement"),
        "{}",
        frame.text()
    );
}

#[test]
fn input_constructor_preserves_caller_options() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      local opts = { name = "preserved.input", text = "hello", pad_left = 2 }
      local input = smelt.input.new(opts)
      assert(input:text() == "hello")
      assert(opts.name == "preserved.input" and opts.text == "hello" and opts.pad_left == 2)
      assert(opts.kind == nil and opts.surface == nil and opts.wrap == nil)
      assert(opts.scrollbar == nil and opts.placeholder == nil)
    "#,
    )
    .expect("preserve caller options");
}

#[test]
fn rejected_input_options_do_not_allocate_resources() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      __input = smelt.input.new({ name = "stable.input", text = "original" })
    "#,
    )
    .expect("create input");
    let before = app.named_resource_counts();
    app.exec_lua_entry(
        r#"
      for i, opts in ipairs({
        { pad_lefft = 2 }, { wrap = "yes" },
        { prefix = { first = 42 } }, { style = { boldd = true } },
      }) do
        opts.name = "invalid.input." .. i
        assert(not pcall(smelt.input.new, opts))
      end
      assert(not pcall(smelt.input.new, {
        name = "stable.input", text = "changed", surface = "typo",
      }))
      assert(__input:text() == "original")
    "#,
    )
    .expect("reject bad inputs");
    assert_eq!(app.named_resource_counts(), before);
}

#[test]
fn view_factories_own_nested_resources_and_registrations() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(r#"
      local ui = smelt.ui
      __external_buf = smelt.buf.new({ name = 'view.shared' })
      __external_buf:set_lines({ 'keep me' })
      __external_win = smelt.win.new(__external_buf, { name = 'view.shared' })
      __external_paint = smelt.paint.new(function() end, { name = 'view.shared' })
      smelt.signal.new('view.scope.test', 0)
      local function factory()
        __scoped_buf = smelt.buf.new({ name = 'view.shared' })
        __scoped_buf:set_lines({ 'temporary' })
        assert(__scoped_buf ~= __external_buf)
        assert(smelt.buf.new({ name = 'view.shared' }) == __scoped_buf)
        __scoped_win = smelt.win.new(__external_buf, { name = 'view.shared', surface = 'inert' })
        assert(__scoped_win ~= __external_win)
        __timer = smelt.timer.after(60000, function() error('expired view timer fired') end)
        __signal = smelt.signal.on('view.scope.test', function() error('expired view subscription fired') end)
        local nested = smelt.bar.new({ name = 'nested.view' })
        nested:set_view(function()
          __scoped_paint = smelt.paint.new(function(s) s:put_str(0, 0, 'nested view') end, { name = 'view.shared' })
          return ui.leaf(__scoped_paint, { size = { 20, 1 } })
        end)
        return ui.hbox({ { nested:node() }, { ui.leaf(__scoped_win) } })
      end
      smelt.statusline:set_view(factory)
    "#).expect("construct nested owned view");
    assert!(app.render_to_frame().text().contains("nested view"));
    app.exec_lua_entry(
        r#"
      smelt.statusline:set_view(nil)
      assert(__scoped_win:buf() == nil and not __scoped_paint:invalidate())
      assert(not __timer:remove() and not __signal:remove())
      assert(__external_buf:line(1) == 'keep me')
      assert(__external_win:buf() == __external_buf and __external_paint:invalidate())
    "#,
    )
    .expect("release view without touching external resources");
}

#[test]
fn rejected_view_factory_preserves_active_view_and_cancels_work() {
    let mut app = TestApp::builder().build();
    let renderers = app.tui.lua.shared().win_renderers.lock().unwrap().len();
    app.exec_lua_entry(r#"
      local ui = smelt.ui
      smelt.statusline:set_view(function()
        __active_view = smelt.paint.new(function(s) s:put_str(0, 0, 'active view') end)
        return ui.leaf(__active_view, { size = { 20, 1 } })
      end)
      local function rejected()
        __failed_timer = smelt.timer.after(60000, function() end)
        __failed_paint = smelt.paint.new(function() end)
        local win = smelt.win.new(smelt.buf.new())
        win:set_renderer(function() end)
        error('reject view')
      end
      assert(not pcall(smelt.statusline.set_view, smelt.statusline, rejected))
      assert(not __failed_timer:remove() and not __failed_paint:invalidate())
      assert(__active_view:invalidate())
      assert(not pcall(smelt.statusline.set_view, smelt.statusline, function() return ui.leaf(smelt.prompt.win) end))
      assert(smelt.prompt.win:buf() ~= nil)
    "#).expect("reject construction atomically");
    assert_eq!(
        app.tui.lua.shared().win_renderers.lock().unwrap().len(),
        renderers
    );
    assert!(app.render_to_frame().text().contains("active view"));
}

#[test]
fn overlay_reservations_combine_geometry_with_numeric_minimum() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.render_silent();
    app.exec_lua_entry(r#"
      local ui = smelt.ui
      local function reserve(height, offset, target)
        local win = smelt.win.new(smelt.buf.new(), { surface = 'inert', scrollbar = false })
        return smelt.overlay.new({ anchor = 'win', target = target or smelt.transcript.win,
          attach = 'nw', row_offset = offset, width = 20, height = height,
          reserve = true, modal = false, border = 'none', layout = ui.leaf(win) })
      end
      smelt.transcript.top_inset(2)
      __reserve_a = reserve(2, 0)
      __reserve_b = reserve(3, 1)
      __reserve_other = reserve(8, 0, smelt.prompt.win)
      assert(not pcall(smelt.overlay.new, { anchor = 'center', reserve = true, layout = ui.vbox({}) }))
    "#).expect("mount overlapping reservations");
    app.render_silent();
    assert_eq!(app.tui.transcript_top_inset(), 4);
    assert!(app.run_lua("__reserve_b:close()"));
    assert_eq!(app.tui.transcript_top_inset(), 2);
    assert!(app.run_lua("__reserve_a:close(); smelt.transcript.top_inset(0)"));
    assert_eq!(app.tui.transcript_top_inset(), 0);
}

#[test]
fn closing_an_overlay_releases_renderers_before_the_next_frame() {
    let mut app = TestApp::builder().build();
    let before = app.tui.lua.shared().win_renderers.lock().unwrap().len();
    app.run_lua_result(
        r#"
        local win = smelt.win.new(smelt.buf.new())
        local overlay = smelt.overlay.new({ layout = smelt.ui.leaf(win) })
        win:set_renderer(function() end)
        overlay:close()
        assert(not pcall(win.set_renderer, win, function() end))
    "#,
    )
    .unwrap();
    assert_eq!(
        app.tui.lua.shared().win_renderers.lock().unwrap().len(),
        before
    );
}

#[test]
fn closed_view_renderers_do_not_accumulate_across_frames() {
    let mut app = TestApp::builder().build();
    app.render_silent();
    let before = app.tui.lua.shared().win_renderers.lock().unwrap().len();
    for _ in 0..16 {
        app.exec_lua_entry(
            r#"
          smelt.statusline:set_view(function()
            local win = smelt.win.new(smelt.buf.new(), { surface = 'inert', scrollbar = false })
            win:set_renderer(function() win:buf():set_lines({ 'temporary renderer' }) end)
            return smelt.ui.leaf(win, { size = { 20, 1 } })
          end)
        "#,
        )
        .expect("mount retained view renderer");
        assert!(app.render_to_frame().text().contains("temporary renderer"));
        assert!(app.run_lua("smelt.statusline:set_view(nil)"));
        app.render_silent();
    }
    assert_eq!(
        app.tui.lua.shared().win_renderers.lock().unwrap().len(),
        before
    );
}

#[test]
fn closing_view_during_render_skips_remaining_closed_renderers() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      __renderer_calls = 0
      smelt.statusline:set_view(function()
        local ui = smelt.ui
        local children = {}
        for i = 1, 2 do
          local win = smelt.win.new(smelt.buf.new(), { surface = 'inert', scrollbar = false })
          win:set_renderer(function()
            __renderer_calls = __renderer_calls + 1
            smelt.statusline:set_view(nil)
          end)
          children[i] = { ui.leaf(win, { size = { 10, 1 } }) }
        end
        return ui.hbox(children)
      end)
    "#,
    )
    .expect("close view inside retained renderer");
    app.render_silent();
    assert_eq!(app.eval_lua::<u64>("return __renderer_calls").unwrap(), 1);
}

#[test]
fn window_delayed_invalidation_uses_cancellable_timer() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      __window_renders = 0
      smelt.statusline:set_view(function()
        __delayed_win = smelt.win.new(smelt.buf.new(), { surface = 'inert', scrollbar = false })
        __delayed_win:set_renderer(function()
          __window_renders = __window_renders + 1
          __delayed_win:buf():set_lines({ 'timer renderer' })
        end)
        return smelt.ui.leaf(__delayed_win, { size = { 20, 1 } })
      end)
    "#,
    )
    .expect("mount delayed window renderer");
    app.render_silent();
    let before = app.eval_lua::<u64>("return __window_renders").unwrap();
    assert!(app.run_lua("assert(__delayed_win:invalidate_after(0):remove())"));
    app.tick_timers();
    app.settle_lua();
    app.render_silent();
    assert_eq!(
        app.eval_lua::<u64>("return __window_renders").unwrap(),
        before
    );
    assert!(app.run_lua("__delayed_win:invalidate_after(0)"));
    app.tick_timers();
    app.settle_lua();
    app.render_silent();
    assert_eq!(
        app.eval_lua::<u64>("return __window_renders").unwrap(),
        before + 1
    );
}

#[test]
fn replacement_views_can_reuse_their_retained_split() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      local ui = smelt.ui
      __retained_split = ui.split('horizontal')
      __split_view = function()
        local a, b = smelt.buf.new(), smelt.buf.new()
        a:set_lines({ 'retained split' }); b:set_lines({ 'second pane' })
        __split_a = smelt.win.new(a, { surface = 'inert', scrollbar = false })
        __split_b = smelt.win.new(b, { surface = 'inert', scrollbar = false })
        return __retained_split:layout(ui.leaf(__split_a), ui.leaf(__split_b))
      end
      smelt.statusline:set_view(__split_view)
      __unrelated_split = ui.split('horizontal')
      ui.source('screen', 'root', function(ctx)
        return __unrelated_split:layout(ctx.next(), ui.vbox({}))
      end)
    "#,
    )
    .expect("mount retained split view");
    app.render_silent();
    app.exec_lua_entry(r#"
      local old = __split_a
      smelt.statusline:set_view(__split_view)
      assert(old:buf() == nil and __split_a:buf() ~= nil)
      local ui, active = smelt.ui, __split_a
      local function leaf()
        return ui.leaf(smelt.win.new(smelt.buf.new(), { surface = 'inert' }))
      end
      local function rejects(factory)
        local ok, err = pcall(function() smelt.statusline:set_view(factory) end)
        assert(not ok and tostring(err):find('split handle can be mounted only once'), tostring(err))
        assert(active:buf() ~= nil)
      end
      rejects(function() return __unrelated_split:layout(leaf(), leaf()) end)
      rejects(function()
        return ui.hbox({
          { __retained_split:layout(leaf(), leaf()) },
          { __retained_split:layout(leaf(), leaf()) },
        })
      end)
    "#).expect("replace only owned splits without allowing duplicate mounts");
    assert!(app.render_to_frame().text().contains("retained split"));
}

#[test]
fn rejected_view_factory_removes_decorations_on_external_windows() {
    let mut app = TestApp::builder().build();
    app.render_silent();
    let trees = app.tui.ui.layout_trees().count();
    app.exec_lua_entry(
        r#"
      local ok = pcall(function()
        smelt.statusline:set_view(function()
          local paint = smelt.paint.new(function() end)
          smelt.prompt.win:decorate({ layout = smelt.ui.leaf(paint) })
          error('reject decorated view')
        end)
      end)
      assert(not ok and smelt.prompt.win:buf() ~= nil)
    "#,
    )
    .expect("reject view after attaching decoration");
    assert_eq!(app.tui.ui.layout_trees().count(), trees);
    app.exec_lua_entry(
        r#"
      smelt.statusline:set_view(function()
        local ui = smelt.ui
        local paint = smelt.paint.new(function() end)
        smelt.prompt.win:decorate({ layout = ui.leaf(paint) })
        return ui.vbox({})
      end)
    "#,
    )
    .expect("mount view with scoped decoration");
    assert_eq!(app.tui.ui.layout_trees().count(), trees + 1);
    assert!(app.run_lua("smelt.statusline:set_view(nil)"));
    assert_eq!(app.tui.ui.layout_trees().count(), trees);
}

#[test]
fn view_factories_cannot_open_dialogs() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      local ok, err = pcall(function()
        smelt.statusline:set_view(function()
          local panel = smelt.ui.text({ text = 'unexpected dialog' })
          smelt.dialog.new({ panels = { { panel } } })
          error('reject dialog view')
        end)
      end)
      assert(not ok and tostring(err):find('open dialogs outside construction'), tostring(err))
      assert(smelt.dialog.current() == nil, 'dialog escaped rejected view construction')
      local panel = smelt.ui.text({ text = 'normal dialog' })
      local dialog = smelt.dialog.new({ panels = { { panel } } })
      assert(smelt.dialog.current() ~= nil)
      dialog:close()
      assert(smelt.dialog.current() == nil)
    "#,
    )
    .expect("keep dialog hosting outside view construction");
    assert!(app.tui.ui.active_docked_surface().is_none());
}

#[test]
fn style_merge_preserves_references_false_values_and_inputs() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
      local base = { hl_group = 'Comment', fg = 'SmeltAccent', bold = true }
      local patch = { bg = false, bold = false, underline = true }
      local merged = smelt.style.merge(base, patch)
      assert(merged.hl_group == 'Comment' and merged.fg == 'SmeltAccent')
      assert(merged.bg == false and merged.bold == false and merged.underline)
      assert(base.bg == nil and base.bold == true and patch.hl_group == nil)
      assert(smelt.style.merge('Comment', { dim = true }).hl_group == 'Comment')
      assert(smelt.style.resolve(merged).bg == false)
      assert(not pcall(smelt.style.merge, base, { boldd = true }))
    "#,
    )
    .expect("compose styles without freezing theme references");
}

/// A window's `close` handler runs once after the window is gone, however it
/// closes: its own `close`, its overlay closing, or a dialog closing.
#[test]
fn close_handlers_run_once_after_the_window_is_removed() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        _G.closed = {}
        local function watched(label)
          local win = smelt.win.new(smelt.buf.new({ readonly = true }), { surface = "readonly_text" })
          win:on("close", function()
            closed[#closed + 1] = label .. (win:content_width() == nil and ":gone" or ":open")
          end)
          return win
        end
        local leaf = watched("leaf")
        smelt.overlay.new({ layout = smelt.ui.leaf(leaf), modal = false })
        leaf:close()
        local first, second = watched("first"), watched("second")
        _G.pair = smelt.overlay.new({ layout = smelt.ui.vbox({
          { smelt.ui.leaf(first), height = 1 },
          { smelt.ui.leaf(second), height = 1 },
        }), modal = false })
        pair:close()
        smelt.dialog.new({
          title = "viewer",
          panels = { { smelt.ui.text({ text = "read only", interactive = true }) } },
          scope = "dialog.viewer",
          on_close = function() closed[#closed + 1] = "dialog" end,
        })
        "#
    ));
    app.settle_lua();
    app.press(KeyCode::Char('q'));
    app.settle_lua();
    let closed = app
        .eval_lua::<String>("return table.concat(closed, ',')")
        .unwrap();
    assert_eq!(closed, "leaf:gone,first:gone,second:gone,dialog");
}

#[test]
fn lua_scroll_by_is_independent_of_wheel_settings_and_other_windows() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
        smelt.settings.wheel = { lines = 7, smooth_ms = 200 }
        local buf = smelt.buf.new()
        local lines = {}
        for i = 1, 100 do lines[i] = tostring(i) end
        buf:set_lines(lines)
        _G.win = smelt.win.new(buf, { surface = 'inert', scrollbar = false })
        smelt.overlay.new({ layout = smelt.ui.leaf(win), modal = false })
    "#,
    )
    .unwrap();
    app.render_silent();
    app.exec_lua_entry(
        r#"
        win:set_scroll(1):scroll_by(3)
        assert(win:scroll().top == 4)
        win:scroll_by(5, { duration_ms = 100 })
        assert(win:scroll().top == 5)
        smelt.transcript.win:scroll_by(-1)
    "#,
    )
    .unwrap();
    app.feed_one(SourceEvent::Tick(100));
    app.render_silent();
    app.exec_lua_entry("assert(win:scroll().top == 9)").unwrap();
}

#[test]
fn win_reveal_and_jump_reject_options_of_the_wrong_type() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry(
        r#"
        local buf = smelt.buf.new()
        buf:set_lines({ "one", "two", "three" })
        local win = smelt.win.new(buf)
        smelt.overlay.new({ layout = smelt.ui.leaf(win), modal = false })

        local function rejects(expected, method, ...)
            local ok, err = pcall(win[method], win, ...)
            assert(not ok, expected)
            assert(tostring(err):find(expected, 1, true), tostring(err))
        end
        rejects("smelt.win.RevealOpts.top_padding: expected integer", "reveal", 1, { top_padding = "two" })
        rejects("smelt.win.RevealOpts.bottom_padding: integer out of range", "reveal", 1, { bottom_padding = -1 })
        rejects("smelt.win.RevealOpts.cursor: expected boolean", "reveal", 1, { cursor = "false" })
        rejects("smelt.win.RevealOpts.jump: expected boolean", "reveal", 1, { jump = 1 })
        rejects("smelt.win.JumpOpts.older: expected integer", "jump", { older = true })
        rejects("smelt.win.JumpOpts.newer: expected integer", "jump", { newer = 1.5 })
        rejects("smelt.win.JumpOpts.previous: expected boolean", "jump", { previous = "yes" })

        win:reveal(3, { top_padding = 4 / 2, jump = true })
        assert(win:cursor() == 3)
        assert(win:jump({ older = 1 }))
        assert(win:cursor() == 1)
    "#,
    )
    .unwrap();
}

/// Reopening a named window returns it showing the new buffer; the same
/// buffer keeps its view.
#[test]
fn named_window_reuse_shows_the_buffer_it_is_given() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local first = smelt.buf.new()
        first:set_lines({ "one", "two", "three" })
        _G.win = smelt.win.new(first, { name = "test.reuse" })
        smelt.overlay.new({ layout = smelt.ui.leaf(win), modal = false })
        win:set_cursor(3)
        _G.same = smelt.win.new(first, { name = "test.reuse" })
        _G.kept_row = same:cursor()
        _G.second = smelt.buf.new()
        second:set_lines({ "fresh" })
        _G.again = smelt.win.new(second, { name = "test.reuse" })
        "#
    ));
    assert!(app
        .eval_lua::<bool>("return same == win and again == win")
        .unwrap());
    assert_eq!(app.eval_lua::<i64>("return kept_row").unwrap(), 3);
    assert!(app
        .eval_lua::<bool>("return again:buf() == second and again:cursor() == 1")
        .unwrap());
}

#[test]
fn overlay_set_layout_keeps_the_frame_and_never_reopens_a_closed_overlay() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 20);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local function leaf(text)
          local buf = smelt.buf.new({ readonly = true })
          buf:set_lines({ text })
          return ui.leaf(smelt.win.new(buf, { scrollbar = false }))
        end
        layout_overlay = smelt.overlay.new({ anchor = "center", width = 30, height = 5,
          title = " FRAME_TITLE ", layout = leaf("FIRST_LAYOUT") })
        second_layout = leaf("SECOND_LAYOUT")
        "#,
    )
    .unwrap();
    assert!(app.run_lua("assert(layout_overlay:set_layout(second_layout))"));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("SECOND_LAYOUT"), "{frame}");
    assert!(!frame.contains("FIRST_LAYOUT"), "{frame}");
    assert!(frame.contains("FRAME_TITLE"), "{frame}");

    assert!(
        app.run_lua("layout_overlay:close(); assert(not layout_overlay:set_layout(second_layout))")
    );
    assert!(!app.render_to_frame().text().contains("SECOND_LAYOUT"));
}

#[test]
fn invalid_overlay_options_leave_new_and_named_views_untouched() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local layout = smelt.ui.leaf(smelt.win.new(smelt.buf.new()))
        smelt.overlay.new({ name = 'live', layout = layout, title = 'original' })
        for _, options in ipairs({
            { modal = 'false' }, { z = -1 }, { widht = 4 },
            { anchor = 'screen_at', corner = 'middle' },
            { anchor = 'region', target = 42 }, { resizable = { top = 'yes' } },
            { anchor = 'center', above_rows = 2 }, { scope = '' },
            { scope = 'test', actions = { submit = false } },
            { scope = 'test', actions = { [1] = function() end } },
        }) do
            options.layout, options.title = layout, 'replacement'
            for _, name in ipairs({'live', 'fresh'}) do
                options.name = name
                assert(not pcall(smelt.overlay.new, options))
            end
        end
    "#,
    )
    .unwrap();
    assert!(app.ui_probe().named_overlay("fresh").is_none());
    let id = app.ui_probe().named_overlay("live").unwrap();
    let overlay = app.ui_probe().overlay(id).unwrap();
    assert_eq!(
        overlay.layout.chrome().title.as_ref().unwrap().text(),
        "original"
    );
}

#[test]
fn named_overlay_open_refreshes_title_in_place() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r#"
            local buf = smelt.buf.new({ name = "perf_panel.buf" })
            local win = smelt.win.new(buf, { name = "perf_panel.win", surface = "inert" })
            smelt.overlay.new({
                name = "perf_panel",
                title = "old title",
                scope = "panel",
                anchor = "screen_at",
                corner = "ne",
                row = 0, col = 0,
                width = 44, height = 14,
                layout = smelt.ui.leaf(win),
            })
            "#,
    )
    .expect("first open");

    let id1 = app
        .ui_probe()
        .named_overlay("perf_panel")
        .expect("named id");
    let title1 = app
        .ui_probe()
        .overlay(id1)
        .and_then(|ov| ov.layout.chrome().title.as_ref().map(|title| title.text()))
        .unwrap_or_default();
    assert_eq!(title1, "old title");
    let owner = crate::smelt_edit::ScopeOwner::Overlay(id1);
    assert_eq!(app.ui_probe().scope_name(owner), Some("panel"));
    app.tui.ui.overlay_mut(id1).unwrap().size_override = Some((32, 8));

    app.run_lua_result(
        r#"
            local buf = smelt.buf.new({ name = "perf_panel.buf" })
            local win = smelt.win.new(buf, { name = "perf_panel.win", surface = "inert" })
            smelt.overlay.new({
                name = "perf_panel",
                title = "new title",
                anchor = "screen_at",
                corner = "ne",
                row = 0, col = 0,
                width = 44, height = 14,
                layout = smelt.ui.leaf(win),
            })
            "#,
    )
    .expect("second open");

    let id2 = app
        .ui_probe()
        .named_overlay("perf_panel")
        .expect("named id after refresh");
    assert_eq!(id1, id2, "same OverlayId across refresh");
    let title2 = app
        .ui_probe()
        .overlay(id2)
        .and_then(|ov| ov.layout.chrome().title.as_ref().map(|title| title.text()))
        .unwrap_or_default();
    assert_eq!(title2, "new title", "title should refresh in place");
    assert_eq!(app.ui_probe().scope_name(owner), None);
    assert_eq!(
        app.ui_probe().overlay(id2).unwrap().size_override,
        Some((32, 8))
    );
}

#[test]
fn named_buf_and_win_survive_across_open_calls() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r#"
            local buf = smelt.buf.new({ name = "x.buf" })
            smelt.win.new(buf, { name = "x.win" })
            "#,
    )
    .expect("first");
    let first_buf = app.ui_probe().named_buf("x.buf").expect("buf 1");
    let first_win = app.ui_probe().named_win("x.win").expect("win 1");

    app.run_lua_result(
        r#"
            local buf = smelt.buf.new({ name = "x.buf" })
            smelt.win.new(buf, { name = "x.win" })
            "#,
    )
    .expect("second");
    let second_buf = app.ui_probe().named_buf("x.buf").expect("buf 2");
    let second_win = app.ui_probe().named_win("x.win").expect("win 2");

    assert_eq!(
        first_buf, second_buf,
        "named buf id stable across re-create"
    );
    assert_eq!(first_win, second_win, "named win id stable across re-open");
}

#[test]
fn named_overlay_refresh_replaces_layout_structure() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r#"
            local buf = smelt.buf.new({ name = "a.buf" })
            local win = smelt.win.new(buf, { name = "a.win" })
            smelt.overlay.new({
                name = "ov",
                anchor = "screen_at", corner = "nw",
                row = 0, col = 0, width = 40, height = 10,
                layout = smelt.ui.leaf(win),
            })
            "#,
    )
    .expect("first open");

    let id = app.ui_probe().named_overlay("ov").expect("named");
    let leaves_before = app
        .ui_probe()
        .overlay(id)
        .map(|ov| ov.layout.leaves_in_order().len())
        .unwrap_or(0);
    assert_eq!(leaves_before, 1);

    app.run_lua_result(
        r#"
            local b1 = smelt.buf.new({ name = "a.buf" })
            local b2 = smelt.buf.new({ name = "b.buf" })
            local w1 = smelt.win.new(b1, { name = "a.win" })
            local w2 = smelt.win.new(b2, { name = "b.win" })
            smelt.overlay.new({
                name = "ov",
                anchor = "screen_at", corner = "nw",
                row = 0, col = 0, width = 40, height = 10,
                layout = smelt.ui.vbox({
                    { smelt.ui.leaf(w1), height = "fill" },
                    { smelt.ui.leaf(w2), height = "fill" },
                }),
            })
            "#,
    )
    .expect("structural refresh");

    let leaves_after = app
        .ui_probe()
        .overlay(id)
        .map(|ov| ov.layout.leaves_in_order().len())
        .unwrap_or(0);
    assert_eq!(leaves_after, 2, "layout should be swapped to 2-leaf vbox");
}

#[test]
fn dialog_body_may_mix_windows_and_paints() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
      local ui = smelt.ui
      local win = smelt.win.new(smelt.buf.new(), {})
      local paint = smelt.paint.new(function(s) s:put_str(0, 0, "painted rule") end)
      smelt.dialog.new({ panels = {
        { win, height = 1 },
        { ui.leaf(paint, { size = { 12, 1 } }), height = 1 },
      }, focus = win })
    "#,
    )
    .unwrap();
    assert!(app.render_to_frame().text().contains("painted rule"));
}

#[test]
fn lua_paint_callback_uses_scoped_tui_host_after_ui_paint() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        _G.__paint_host_seen = false
        _G.__paint = smelt.paint.new(function(slice)
            _G.__paint_host_seen = smelt.session.id() ~= ""
            _G.__paint_size = { slice:width(), slice:height() }
            _G.__paint_set_ok, _G.__paint_set_err = pcall(function()
                slice:set(0, 0, "X", { bold = true })
            end)
        end)
        _G.__paint_overlay = smelt.overlay.new({
            anchor = "screen_at",
            corner = "nw",
            row = 0,
            col = 0,
            width = 5,
            height = 3,
            layout = smelt.ui.leaf(_G.__paint),
        })
        "#,
    ));

    let frame = app.render_to_frame();

    assert!(app.eval_lua::<bool>("return _G.__paint_host_seen").unwrap());
    let (set_ok, set_error) = app
        .eval_lua::<(bool, Option<String>)>("return _G.__paint_set_ok, _G.__paint_set_err")
        .unwrap();
    assert!(set_ok, "paint write failed: {set_error:?}");
    let (paint_width, paint_height) = app
        .eval_lua::<(u16, u16)>("return _G.__paint_size[1], _G.__paint_size[2]")
        .unwrap();
    assert!(
        frame.text().contains('X'),
        "paint size: {paint_width}x{paint_height}; frame: {}",
        frame.text()
    );
}

#[test]
fn statusline_explicit_invalidation_repaints_plugin_state() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        _G.__plugin_status_text = "retained status before"
        smelt.statusline.win:set_renderer(function(win)
          win:buf():set_lines({ _G.__plugin_status_text })
        end)
        "#,
    ));

    let initial = app.render_to_frame();
    assert!(initial.rows[11].contains("retained status before"));

    assert!(app.run_lua(r#"_G.__plugin_status_text = "retained status after""#));
    let retained = app.render_to_frame();
    assert!(retained.rows[11].contains("retained status before"));
    assert!(!retained.rows[11].contains("retained status after"));

    assert!(app.run_lua(r#"smelt.statusline:invalidate()"#));
    let invalidated = app.render_to_frame();
    assert!(invalidated.rows[11].contains("retained status after"));
}

#[test]
fn headerline_explicit_invalidation_recomposes_plugin_visibility() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        _G.__plugin_header_visible = false
        smelt.headerline:add("retained-visibility-probe", function()
          if _G.__plugin_header_visible then return { text = "retained header visible" } end
        end)
        "#,
    ));

    let initial = app.render_to_frame();
    assert!(!initial.text().contains("retained header visible"));

    assert!(app.run_lua(r#"_G.__plugin_header_visible = true"#));
    let retained = app.render_to_frame();
    assert!(!retained.text().contains("retained header visible"));

    assert!(app.run_lua(r#"smelt.headerline:invalidate()"#));
    let invalidated = app.render_to_frame();
    assert!(invalidated.rows[0].contains("retained header visible"));
}

#[test]
fn statusline_grows_with_item_rows_in_the_same_frame() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    app.render_silent();
    assert!(app.run_lua(
        r#"
        _G.__reg = smelt.statusline:add("rows", function()
          return {
            { text = "second row", row = 2 },
            { text = "third row", row = 3, align_right = true },
          }
        end)
        "#,
    ));

    let grown = app.render_to_frame();
    assert_eq!(
        app.eval_lua::<u16>("return smelt.statusline:rows()")
            .unwrap(),
        3
    );
    assert!(grown.rows[10].contains("second row"), "{}", grown.text());
    assert!(
        grown.rows[11].trim_end().ends_with("third row"),
        "{}",
        grown.text()
    );
    let prompt = app
        .ui_probe()
        .split_rect(crate::app::PROMPT_WIN)
        .expect("prompt rect");
    assert!(
        prompt.bottom() <= 9,
        "prompt chrome must sit above the statusline"
    );

    assert!(app.run_lua("_G.__reg:remove()"));
    let shrunk = app.render_to_frame();
    assert_eq!(
        app.eval_lua::<u16>("return smelt.statusline:rows()")
            .unwrap(),
        1
    );
    assert!(!shrunk.text().contains("second row"), "{}", shrunk.text());
}

#[test]
fn statusline_negative_rows_count_from_the_bottom() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    app.render_silent();
    assert!(app.run_lua(
        r#"
        smelt.statusline:add("rows", function()
          return {
            { text = "last row", row = -1 },
            { text = "above last", row = -2 },
            { text = "after top", row = 5 },
          }
        end)
        "#,
    ));

    let frame = app.render_to_frame();
    assert!(frame.rows[9].contains("after top"), "{}", frame.text());
    assert!(frame.rows[10].contains("above last"), "{}", frame.text());
    assert!(frame.rows[11].contains("last row"), "{}", frame.text());
}

#[test]
fn statusline_view_can_be_replaced_by_a_paint() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        smelt.statusline:set_view(function()
          local paint = smelt.paint.new(function(slice)
            for y = 0, slice:height() - 1 do slice:put_str(0, y, "painted " .. y) end
          end)
          return smelt.ui.leaf(paint, { size = { 0, 2 } })
        end)
        "#,
    ));

    let frame = app.render_to_frame();
    assert!(frame.rows[10].starts_with("painted 0"), "{}", frame.text());
    assert!(frame.rows[11].starts_with("painted 1"), "{}", frame.text());

    assert!(app.run_lua("smelt.statusline:set_view(nil)"));
    let restored = app.render_to_frame();
    assert!(!restored.text().contains("painted"), "{}", restored.text());
}

#[test]
fn bar_namespaces_are_public_and_match_required_modules() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        assert(smelt.statusline == require("smelt.statusline"))
        assert(smelt.headerline == require("smelt.headerline"))
        assert(smelt.tips == require("smelt.tips"))
        "#,
    ));
}

#[test]
fn statusline_add_returns_identity_guarded_reg() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        _G.__first = smelt.statusline:add("probe", function()
          return { { text = "first source", align_right = true } }
        end)
        "#,
    ));
    assert!(app.render_to_frame().rows[11].contains("first source"));

    assert!(app.run_lua(
        r#"
        smelt.statusline:add("probe", function()
          return { { text = "second source", align_right = true } }
        end)
        _G.__first:remove()
        "#,
    ));
    let replaced = app.render_to_frame();
    assert!(replaced.rows[11].contains("second source"));
    assert!(!replaced.rows[11].contains("first source"));

    assert!(app.run_lua(r#"smelt.statusline:remove("probe")"#));
    assert!(!app.render_to_frame().rows[11].contains("second source"));
}

#[test]
fn statusline_add_rejects_invalid_arguments() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        assert(not pcall(smelt.statusline.add, "", function() return {} end))
        assert(not pcall(smelt.statusline.add, "x", "not a function"))
        assert(not pcall(smelt.headerline.add, "", function() return { text = "" } end))
        assert(not pcall(smelt.headerline.add, "x", "not a function"))
        "#,
    ));
}

#[test]
fn headerline_add_reg_removes_only_its_own_source() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        _G.__reg = smelt.headerline:add("probe", function()
          return { text = "header one" }
        end)
        "#,
    ));
    assert!(app.render_to_frame().rows[0].contains("header one"));

    assert!(app.run_lua(
        r#"
        smelt.headerline:add("probe", function()
          return { text = "header two" }
        end)
        _G.__reg:remove()
        "#,
    ));
    assert!(app.render_to_frame().rows[0].contains("header two"));

    assert!(app.run_lua(r#"smelt.headerline:remove("probe")"#));
    assert!(!app.render_to_frame().text().contains("header two"));
}

#[test]
fn statusline_cursor_position_follows_each_keystroke() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(40, 12);
    app.render_silent();
    for (typed, col) in [("a", 2), ("b", 3), ("c", 4)] {
        app.type_text(typed);
        let frame = app.render_to_frame();
        let position = format!("1:{col} ");
        assert!(
            frame.rows.iter().any(|row| row.contains(&position)),
            "after typing {typed:?} the statusline shows {position:?}: {:#?}",
            frame.rows
        );
    }
}

#[test]
fn lua_examples_load_as_init_lua_and_render_without_errors() {
    for (name, source) in [
        (
            "statusline",
            include_str!("../../../../../docs/lua-examples/statusline.lua"),
        ),
        (
            "override",
            include_str!("../../../../../docs/lua-examples/override.lua"),
        ),
        (
            "mode_keybinds",
            include_str!("../../../../../docs/lua-examples/mode_keybinds.lua"),
        ),
        (
            "plugin",
            include_str!("../../../../../docs/lua-examples/plugin.lua"),
        ),
        (
            "per_project",
            include_str!("../../../../../docs/lua-examples/per_project.lua"),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init.lua");
        std::fs::write(&init, source).unwrap();
        let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
        app.set_terminal_size(100, 20);
        app.fire_launch_ready();
        let frame = app.render_to_frame();
        let notification = app.toast().map(|n| n.summary);
        assert_eq!(notification, None, "{name}.lua\n{}", frame.text());
    }
}

#[test]
fn statusline_sources_get_the_width_and_clip_what_overflows() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 12);
    assert!(app.run_lua(
        r#"
        smelt.statusline:clear()
        smelt.statusline:add("rows", function(ctx)
          _G.__width = ctx.width
          return { { text = string.rep("=", ctx.width), row = 2 }, { text = string.rep("x", 60), row = 3 } }
        end)
        "#,
    ));
    let frame = app.render_to_frame();
    let width = app.eval_lua::<u16>("return _G.__width").unwrap();
    assert_eq!(width, 40);
    assert_eq!(frame.rows[10], "=".repeat(40), "{}", frame.text());
    assert_eq!(
        frame.rows[11],
        format!("{}…", "x".repeat(39)),
        "an item wider than the bar is cut, not dropped"
    );

    app.set_terminal_size(30, 12);
    let frame = app.render_to_frame();
    assert_eq!(app.eval_lua::<u16>("return _G.__width").unwrap(), 30);
    assert_eq!(frame.rows[10], "=".repeat(30), "{}", frame.text());
}

/// A UI in another process has to know which functions concern its session.
#[test]
fn every_public_function_has_a_home() {
    let mut app = TestApp::builder().build();
    assert!(app.run_bundled_lua("_G.homes = __smelt_internal.remote.homes"));
    let problems = app
        .eval_lua::<Vec<String>>(
            r#"
      local known, shared, problems = {}, {}, {}
      local function add(path)
        if known[path] then problems[#problems + 1] = path .. " has two homes" end
        known[path] = true
        shared[path:match("^[^.]+")] = true
        local at = smelt
        for name in path:gmatch("[^.]+") do at = type(at) == "table" and at[name] or nil end
        if type(at) ~= "function" then problems[#problems + 1] = path .. " does not exist" end
      end
      for _, list in ipairs(homes.functions) do for _, path in ipairs(list) do add(path) end end
      for _, list in ipairs(homes.by_name) do for path in pairs(list) do add(path) end end
      local own = {}
      for _, name in ipairs(homes.modules) do
        own[name] = true
        if type(smelt[name]) ~= "table" then problems[#problems + 1] = name .. " is no module" end
        if shared[name] then problems[#problems + 1] = name .. " has functions of the session" end
      end
      for name, module in pairs(smelt) do
        if type(module) == "table" and shared[name] then
          for fn, value in pairs(module) do
            local path = name .. "." .. tostring(fn)
            if type(value) == "function" and not known[path] then problems[#problems + 1] = path .. " has no home" end
          end
        elseif not own[name] and not known[name] and (type(module) == "table" or type(module) == "function") then
          problems[#problems + 1] = name .. " has no home"
        end
      end
      table.sort(problems)
      return problems
    "#,
        )
        .unwrap();
    assert!(
        problems.is_empty(),
        "decide in bootstrap/remote.lua where these run: {problems:#?}"
    );
}
