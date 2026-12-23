use super::display_tools::{display_tool, save_swatch};
use super::transcript_scroll::wheel_and_render;
use super::*;
use crate::smelt_edit::Rect;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

fn paint(app: &mut TestApp) {
    for _ in 0..3 {
        app.render_silent();
        app.dispatch_ui_window_events(false);
    }
}

fn window(app: &TestApp, name: &str) -> WinId {
    app.ui_probe().named_win(name).unwrap()
}

fn rect(app: &TestApp, name: &str) -> Rect {
    app.ui_probe()
        .win(window(app, name))
        .unwrap()
        .viewport
        .unwrap()
        .rect
}

fn mouse(app: &mut TestApp, kind: MouseEventKind, x: u16, y: u16) {
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind,
        row: y,
        column: x,
        modifiers: KeyModifiers::NONE,
    })));
    paint(app);
}

fn chord(app: &mut TestApp, key: char) {
    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.type_char(key);
    paint(app);
}

fn open(app: &mut TestApp, placement: &str) {
    app.set_terminal_size(140, 44);
    app.run_lua_result(r#"
        local ui = smelt.ui
        local function window(name)
            local buf = smelt.buf.new()
            buf:set_lines({'one', 'two', 'three', 'four', 'five'})
            return smelt.win.new(buf, { name = name, surface = 'readonly_text', vim_enabled = true, wrap = false })
        end
        a, b, c = window('resize.a'), window('resize.b'), window('resize.c')
        local inner = ui.split('vertical', { size = '50%', min_first = 4, min_second = 5 })
        split_layout = ui.split('horizontal', { size = 40, min_first = 15, min_second = 18 })
            :layout(ui.leaf(a), inner:layout(ui.leaf(b), ui.leaf(c)))
        local leaves = ui.leaves(split_layout)
        assert(#leaves == 3 and leaves[1] == a and leaves[3] == c and leaves[1] ~= c)
    "#).unwrap();
    match placement {
        "root" => app.run_lua_result("root = smelt.ui.source('screen', 'root', function() return split_layout end)").unwrap(),
        "overlay" => app.run_lua_result("surface = smelt.overlay.new({layout = split_layout, anchor = 'center', width = 120, height = 30, border = 'none'})").unwrap(),
        "dialog" => app.run_lua_result("surface = smelt.dialog.new({panels = {{split_layout}}, height = 28, focus = a})").unwrap(),
        _ => unreachable!(),
    }
    drive_lua_tasks(app);
    paint(app);
    app.run_lua_result("a:focus()").unwrap();
    paint(app);
}

#[test]
fn stashing_expanded_multiline_prompt_keeps_top_bar_visible() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(60, 20);
    app.type_text("first line\nsecond line\nthird line");
    paint(&mut app);
    let top = rect(&app, "smelt.prompt.top");
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, top.y);
    mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 1, 0);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 1, 0);
    let before = app.render_to_frame().text();
    assert!(before.contains("test-model"), "{before}");
    let expanded_top = rect(&app, "smelt.prompt.top").y;

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    let frame = app.render_to_frame().text();
    assert_eq!(app.state().prompt_text, "");
    assert!(frame.contains("◌ stashed"), "{frame}");
    assert!(
        frame.contains("test-model"),
        "top bar disappeared:\n{frame}"
    );
    assert_eq!(rect(&app, "smelt.prompt.queue").height, 1);
    assert_eq!(rect(&app, "smelt.prompt.top").height, 1);

    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    paint(&mut app);
    assert_eq!(rect(&app, "smelt.prompt.top").y, expanded_top);
    assert_eq!(
        app.state().prompt_text,
        "first line\nsecond line\nthird line"
    );
    app.press_mod(KeyCode::Char('s'), KeyModifiers::CONTROL);
    paint(&mut app);

    let top = rect(&app, "smelt.prompt.top");
    let row = top.y + top.height - 1;
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, row);
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        1,
        row + 1,
    );
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 1, row + 1);
    assert_eq!(
        rect(&app, "smelt.prompt.top").y,
        top.y + 1,
        "the first drag step must resize from the visible prompt height"
    );
}

#[test]
fn split_layout_resolution_storage_scales_linearly() {
    smelt_perf::alloc::enable();
    use smelt_term::{Axis, LayoutTree, NoopSizer, PaintId, Split, SplitOptions};
    fn allocated(count: u64) -> u64 {
        let mut tree = LayoutTree::leaf(PaintId(1));
        for index in 2..=count {
            tree = LayoutTree::split(
                Split::new(Axis::Horizontal, SplitOptions::default()),
                tree,
                LayoutTree::leaf(PaintId(index)),
            );
        }
        let before = smelt_perf::alloc::thread_snapshot().1;
        let resolved = tree.resolve(Rect::new(0, 0, 200, 40), &NoopSizer);
        let bytes = smelt_perf::alloc::thread_snapshot().1 - before;
        assert_eq!(resolved.leaves().count(), count as usize);
        bytes
    }
    let small = allocated(256);
    let large = allocated(1024);
    assert!(
        large < small * 5,
        "superlinear layout allocations: {small} -> {large}"
    );
    assert!(
        large < 2_000_000,
        "1024-pane resolution allocated {large} bytes"
    );
}

#[test]
fn retained_splits_reject_invalid_minima_and_duplicate_mounts() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local a = smelt.win.new(smelt.buf.new())
        local b = smelt.win.new(smelt.buf.new())
        local c = smelt.win.new(smelt.buf.new())
        for _, value in ipairs({-1, 65536, 1.5, '2'}) do
            assert(not pcall(ui.split, 'horizontal', {min_first = value}))
            assert(not pcall(ui.split, 'horizontal', {min_second = value}))
        end
        local split = ui.split('horizontal', {min_first = 0, min_second = 65535})
        local duplicate = ui.split('horizontal'):layout(split:layout(ui.leaf(a), ui.leaf(b)),
            split:layout(ui.leaf(a), ui.leaf(c)))
        assert(#ui.leaves(duplicate) == 3)
        local ok, err = pcall(smelt.overlay.new, {layout = duplicate})
        assert(not ok and tostring(err):find('only once'), tostring(err))
    "#,
    )
    .unwrap();
}

#[test]
fn retained_splits_reject_cross_surface_mounts_and_allow_named_refresh() {
    for placement in ["overlay", "root", "dialog", "decoration"] {
        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            ui = smelt.ui
            a = smelt.win.new(smelt.buf.new())
            b = smelt.win.new(smelt.buf.new())
            c = smelt.win.new(smelt.buf.new())
            d = smelt.win.new(smelt.buf.new())
            split = ui.split('horizontal', {size = 20})
            function pair(first, second) return split:layout(ui.leaf(first), ui.leaf(second)) end
            surface = smelt.overlay.new({name = 'shared-split', layout = pair(a, b)})
            refreshed = smelt.overlay.new({name = 'shared-split', layout = pair(a, b)})
            assert(tostring(surface) == tostring(refreshed))
        "#,
        )
        .unwrap();
        let mount = match placement {
            "overlay" => "smelt.overlay.new({layout = pair(c, d)})",
            "root" => "root = smelt.ui.source('screen', 'root', function() return pair(c, d) end)",
            "dialog" => "smelt.dialog.new({panels = {{pair(c, d)}}, focus = c})",
            "decoration" => "a:decorate({layout = pair(c, d)})",
            _ => unreachable!(),
        };
        if placement == "root" {
            app.clear_lua_messages();
            app.run_lua_result(mount).unwrap();
            paint(&mut app);
            assert!(
                app.lua_probe()
                    .core_shared()
                    .session
                    .messages
                    .lock()
                    .unwrap()
                    .entries()
                    .iter()
                    .any(|entry| entry.full.contains("only once")),
                "{placement}"
            );
            app.run_lua_result("root:remove()").unwrap();
        } else {
            app.run_lua_result(&format!(
                "local ok, err = pcall(function() {mount} end); assert(not ok and tostring(err):find('only once'), tostring(err))"
            )).unwrap();
        }
        app.run_lua_result("surface:close(); remounted = smelt.overlay.new({layout = pair(c, d)})")
            .unwrap();
    }
}

#[test]
fn retained_splits_reject_duplicate_mounts_inside_dialog_stages() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local a = smelt.win.new(smelt.buf.new())
        local b = smelt.win.new(smelt.buf.new())
        local c = smelt.win.new(smelt.buf.new())
        local split = ui.split('horizontal')
        smelt.dialog.new({panels = {{split:layout(ui.leaf(a), ui.leaf(b))}}, focus = a})
        smelt.ui.source('screen', 'root', function(ctx)
            return split:layout(ctx.data.dialog, ui.leaf(c))
        end)
    "#,
    )
    .unwrap();
    paint(&mut app);
    assert!(app
        .lua_probe()
        .core_shared()
        .session
        .messages
        .lock()
        .unwrap()
        .entries()
        .iter()
        .any(|entry| entry.full.contains("only once")));
}

#[test]
fn resizable_layouts_compose_in_root_overlay_and_dialog() {
    for placement in ["root", "overlay", "dialog"] {
        let mut app = TestApp::builder().build();
        open(&mut app, placement);
        let initial = rect(&app, "resize.a");
        let right = rect(&app, "resize.b");
        chord(&mut app, '>');
        assert_eq!(
            rect(&app, "resize.a").width,
            initial.width + 4,
            "{placement}"
        );
        assert_eq!(rect(&app, "resize.b").width, right.width - 4, "{placement}");
        assert_eq!(app.ui_probe().focus(), Some(window(&app, "resize.a")));
        chord(&mut app, '<');
        assert_eq!(rect(&app, "resize.a"), initial);

        app.run_lua_result("b:focus()").unwrap();
        chord(&mut app, '>');
        assert_eq!(rect(&app, "resize.b").width, right.width + 4, "{placement}");
        let before = rect(&app, "resize.b");
        chord(&mut app, '+');
        assert_eq!(
            rect(&app, "resize.b").height,
            before.height + 1,
            "{placement}"
        );
        chord(&mut app, '-');
        assert_eq!(rect(&app, "resize.b").height, before.height);
        app.run_lua_result("assert(c:resize('height', 2))").unwrap();
        paint(&mut app);
        assert_eq!(rect(&app, "resize.b").height, before.height - 2);

        chord(&mut app, '=');
        let left = rect(&app, "resize.a");
        let upper = rect(&app, "resize.b");
        let lower = rect(&app, "resize.c");
        assert!(left.width.abs_diff(upper.width) <= 1);
        assert!(upper.height.abs_diff(lower.height) <= 1);
        let border = upper.y + upper.height;
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            upper.x + 3,
            border,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            upper.x + 3,
            border + 3,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            upper.x + 3,
            border + 3,
        );
        assert_eq!(rect(&app, "resize.b").height, upper.height + 3);
        assert_eq!(rect(&app, "resize.c").height, lower.height - 3);
        assert_eq!(app.ui_probe().focus(), Some(window(&app, "resize.b")));
        assert!(app.ui_probe().capture().is_none());
    }
}

#[test]
fn split_drag_clamps_and_keyboard_cancels_capture() {
    let mut app = TestApp::builder().build();
    open(&mut app, "overlay");
    let left = rect(&app, "resize.a");
    let col = left.x + left.width;
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        col,
        left.y + 3,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        u16::MAX,
        left.y + 3,
    );
    assert_eq!(rect(&app, "resize.b").width, 18);
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        0,
        left.y + 3,
    );
    assert_eq!(rect(&app, "resize.a").width, 15);
    chord(&mut app, '=');
    assert!(app.ui_probe().capture().is_none());
    let balanced = rect(&app, "resize.a");
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        u16::MAX,
        left.y + 3,
    );
    assert_eq!(rect(&app, "resize.a"), balanced);
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        u16::MAX,
        left.y + 3,
    );

    let col = balanced.x + balanced.width;
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        col,
        balanced.y + 3,
    );
    assert!(app.ui_probe().capture().is_some());
    app.run_lua_result("surface:close()").unwrap();
    paint(&mut app);
    assert!(app.ui_probe().capture().is_none());
}

#[test]
fn retained_lua_split_controls_survive_replacing_children_and_restore_preferences() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    app.run_lua_result(r#"
        local ui = smelt.ui
        retained = ui.split('horizontal', {size = 40, resize = 'cells', min_first = 15, min_second = 18,
            divider = {normal = {fg = '#123456', bg = '#654321'}, active = {fg = '#abcdef'}}})
        child = b
        root = smelt.ui.source('screen', 'root', function()
            return retained:layout(ui.leaf(a), ui.leaf(child))
        end)
    "#).unwrap();
    paint(&mut app);
    app.run_lua_result("assert(retained:resize(10)); assert(retained:size() == 50); child = c; smelt.ui.invalidate()")
        .unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 50);
    assert_eq!(rect(&app, "resize.c").width, 89);
    app.set_terminal_size(30, 14);
    paint(&mut app);
    app.run_lua_result("assert(retained:size() == 50)").unwrap();
    app.set_terminal_size(140, 44);
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 50);
    app.run_lua_result("assert(retained:equalize()); assert(type(retained:size()) == 'number'); assert(retained:reset()); assert(retained:size() == 40); assert(retained:set_size('ratio:1/3')); saved = retained:size(); assert(saved == 'ratio:1/3')")
        .unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 46);
    app.run_lua_result("assert(retained:set_size(60)); assert(retained:set_size(saved)); assert(not retained:set_size(saved)); assert(not pcall(function() retained:set_size('ratio:2/1') end))")
        .unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 46);
}

#[test]
fn split_ratio_survives_composer_rebuild_and_terminal_resize() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    app.run_lua_result("assert(a:resize('width', 10))").unwrap();
    paint(&mut app);
    let initial = rect(&app, "resize.a");
    app.run_lua_result("smelt.ui.invalidate()").unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a"), initial);
    app.set_terminal_size(30, 14);
    paint(&mut app);
    assert!(rect(&app, "resize.a").width > 0);
    assert!(rect(&app, "resize.b").width > 0);
    app.set_terminal_size(140, 44);
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a"), initial);
}

#[test]
fn window_resize_uses_overlay_bounds_without_a_split() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 44);
    app.run_lua_result(r#"
        a = smelt.win.new(smelt.buf.new(), {name = 'resize.a', surface = 'readonly_text'})
        surface = smelt.overlay.new({layout = smelt.ui.leaf(a), anchor = 'center', width = 60, height = 16,
            min_width = 30, max_width = 90, min_height = 8, max_height = 24})
        a:focus()
    "#).unwrap();
    paint(&mut app);
    let before = rect(&app, "resize.a");
    chord(&mut app, '>');
    assert_eq!(rect(&app, "resize.a").width, before.width + 4);
    app.run_lua_result("assert(a:resize('width', 2147483647)); assert(a:resize('height', -2147483648)); assert(not a:equalize())").unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 90 - (60 - before.width));
    assert_eq!(rect(&app, "resize.a").height, 8 - (16 - before.height));
    assert_eq!(app.ui_probe().focus(), Some(window(&app, "resize.a")));
}

#[test]
fn fit_sized_split_honors_declared_size_and_minima() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 44);
    app.run_lua_result(r#"
        a = smelt.win.new(smelt.buf.new(), {name = 'resize.a', surface = 'readonly_text', wrap = false})
        b = smelt.win.new(smelt.buf.new(), {name = 'resize.b', surface = 'readonly_text', wrap = false})
        local ui = smelt.ui
        surface = smelt.overlay.new({
            layout = ui.split('horizontal', {size = 40, min_first = 15, min_second = 18}):layout(ui.leaf(a), ui.leaf(b)),
            anchor = 'center', height = 12, border = 'none'
        })
    "#).unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 40);
    assert_eq!(rect(&app, "resize.b").width, 18);
    app.run_lua_result("a:equalize()").unwrap();
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 29);
    assert_eq!(rect(&app, "resize.b").width, 29);
}

#[test]
fn split_options_and_dialog_composition_are_validated() {
    let mut app = TestApp::builder().build();
    open(&mut app, "overlay");
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local first = ui.leaf(a)
        for _, size in ipairs({'fit', 'fill', 'ratio:1/0', 'min:5', -1, 65536, 1.5, '101%', 'ratio:2/1'}) do
            assert(not pcall(ui.split, 'horizontal', {size = size}), tostring(size))
        end
        assert(not pcall(ui.split, 'horizontal', {resize = 'unknown'}))
        assert(not pcall(ui.split, 'horizontal', {pane = 'third'}))
        assert(not pcall(ui.source, 'screen.left', 'bad', function() end, {height = 'wide'}))
        assert(not pcall(function() a:resize('depth', 1) end))
        assert(not pcall(smelt.dialog.new, {panels = {}}))
        assert(not pcall(smelt.dialog.new, {panels = {{ui.vbox({})}}}))
        assert(#ui.leaves(ui.split('horizontal'):layout(first, first)) == 1)
    "#,
    )
    .unwrap();
}

#[test]
fn composed_dialog_fits_its_body_and_resizes_without_a_matching_split() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 44);
    app.run_lua_result(r#"
        local ui = smelt.ui
        local buf = smelt.buf.new()
        buf:set_lines({'one', 'two', 'three', 'four', 'five'})
        a = smelt.win.new(buf, {name = 'resize.a', surface = 'readonly_text'})
        b = smelt.win.new(smelt.buf.new(), {name = 'resize.b', surface = 'readonly_text'})
        surface = smelt.dialog.new({panels = {{ui.split('horizontal'):layout(ui.leaf(a), ui.leaf(b))}}, focus = a})
    "#).unwrap();
    drive_lua_tasks(&mut app);
    paint(&mut app);
    let before = rect(&app, "resize.a");
    assert_eq!(before.height, 5);
    chord(&mut app, '+');
    assert_eq!(rect(&app, "resize.a").height, before.height + 1);
    assert_eq!(app.ui_probe().focus(), Some(window(&app, "resize.a")));
}

#[test]
fn fit_dialog_remeasures_when_a_parser_backed_buffer_gets_new_source() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 44);
    app.run_lua_result(
        r#"
        notes = smelt.buf.new({mode = 'markdown', readonly = true})
        notes:set_source('loading')
        local leaf = smelt.win.new(notes, {name = 'resize.notes', surface = 'readonly_text'})
        smelt.dialog.new({panels = {{ leaf}}, focus = leaf})
    "#,
    )
    .unwrap();
    drive_lua_tasks(&mut app);
    paint(&mut app);
    assert_eq!(rect(&app, "resize.notes").height, 1);

    app.run_lua_result("notes:set_source('- one\\n- two\\n- three\\n- four')")
        .unwrap();
    // The app renders one frame per change; it must already be sized right.
    app.render_silent();
    assert_eq!(rect(&app, "resize.notes").height, 4);
}

#[test]
fn frames_preserve_child_chrome_and_natural_size_while_stretching() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(140, 44);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        a = smelt.win.new(smelt.buf.new(), {name = 'resize.a', surface = 'readonly_text'})
        local body = ui.frame(ui.frame(ui.leaf(a, {size = {10, 5}}), {border = 'single'}),
            {border = 'single', padding = 1, title = 'frame'})
        surface = smelt.overlay.new({layout = body, anchor = 'center', border = 'none'})
        a:focus()
        assert(#ui.leaves(body) == 1)
    "#,
    )
    .unwrap();
    paint(&mut app);
    let before = rect(&app, "resize.a");
    assert_eq!((before.width, before.height), (10, 5));
    chord(&mut app, '>');
    chord(&mut app, '+');
    let after = rect(&app, "resize.a");
    assert_eq!((after.width, after.height), (14, 6));
}

#[test]
fn fixed_cell_split_restores_user_width_after_terminal_clamping() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local body = ui.split('horizontal', {size = 40, min_first = 15, min_second = 18, resize = 'cells'})
            :layout(ui.leaf(a), ui.leaf(b))
        root = smelt.ui.source('screen', 'root', function() return body end)
    "#,
    )
    .unwrap();
    paint(&mut app);
    chord(&mut app, '>');
    assert_eq!(rect(&app, "resize.a").width, 44);
    app.set_terminal_size(40, 44);
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 21);
    app.set_terminal_size(140, 44);
    paint(&mut app);
    assert_eq!(rect(&app, "resize.a").width, 44);
}

#[test]
fn closed_windows_cannot_resize_retained_layouts() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    app.run_lua_result("a:close(); assert(not a:resize('width', 4)); assert(not a:equalize())")
        .unwrap();
}

#[test]
fn removing_a_captured_split_restores_content_dragging() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    let initial = rect(&app, "resize.a");
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        initial.x + initial.width,
        initial.y + 2,
    );
    assert!(app.ui_probe().capture().is_some());
    app.run_lua_result(
        "root = smelt.ui.source('screen', 'root', function() return smelt.ui.leaf(a) end)",
    )
    .unwrap();
    paint(&mut app);
    assert!(app.ui_probe().capture().is_none());
    let area = rect(&app, "resize.a");
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        area.x,
        area.y,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 2,
        area.y + 3,
    );
    assert!(app
        .ui_probe()
        .win(window(&app, "resize.a"))
        .unwrap()
        .drag_active());
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        area.x + 2,
        area.y + 3,
    );
}

#[test]
fn dragging_a_split_rewraps_the_prompt_without_a_terminal_resize() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 32);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        local split = ui.split('horizontal', { size = 75, resize = 'cells' })
        local notes = ui.text({text = 'notes'})
        ui.source('screen', 'body', function(ctx)
            return split:layout(ctx.parts.center, ui.leaf(notes))
        end)
        smelt.prompt.set_text(string.rep('x', 65))
    "#,
    )
    .unwrap();
    paint(&mut app);
    let prompt = |app: &TestApp| app.split_rect(crate::app::PROMPT_WIN).unwrap();
    assert_eq!(prompt(&app).height, 1);
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 75, 4);
    mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 50, 4);
    assert_eq!(prompt(&app).width, 50);
    assert_eq!(prompt(&app).height, 2);
}

#[test]
fn screen_split_drag_keeps_right_width_and_panel_constraints() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        smelt.settings.splits['screen.right'] = 24
        ui.source('screen.left', 'notes', function()
            left = ui.text({text = 'left'})
            return left
        end, {height = 'fill'})
        ui.source('screen.right', 'list', function()
            list = ui.text({text = 'right'})
            return list
        end, {height = 'fill', order = 1})
        ui.source('screen.right', 'footer', function()
            footer = ui.text({text = 'footer'})
            return footer
        end, {height = 3, order = 2})
        ui.source('screen.right', 'footer', function() return nil end, {height = 7, order = 0})
    "#,
    )
    .unwrap();
    paint(&mut app);
    app.run_lua_result(
        r#"
        assert(left:rect().height == list:rect().height + 3)
        assert(footer:rect().height == 3 and footer:rect().y > list:rect().y)
        assert(list:rect().width == 24, list:rect().width)
    "#,
    )
    .unwrap();
    let x = 120 - 24 - 1;
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, 4);
    mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x - 5, 4);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x - 5, 4);
    app.set_terminal_size(140, 32);
    paint(&mut app);
    app.run_lua_result(
        r#"
        assert(list:rect().width == 29 and list:rect().x == 111)
        assert(smelt.state.persistent('splits'):get('screen.right') == 29)
    "#,
    )
    .unwrap();
    app.set_terminal_size(55, 25);
    paint(&mut app);
    assert_eq!(
        app.ui_probe()
            .split_rect(crate::app::PROMPT_WIN)
            .unwrap()
            .width,
        55
    );
    app.set_terminal_size(120, 30);
    paint(&mut app);
    app.run_lua_result("assert(list:rect().width == 29)")
        .unwrap();
    app.assert_invariants();
}

#[test]
fn keyed_split_remembers_dragged_size_and_follows_configured_default() {
    let mut app = TestApp::builder().build();
    open(&mut app, "root");
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        smelt.settings.splits.test_view = 30
        keyed = ui.split('horizontal', {key = 'test_view', size = 40, resize = 'cells', min_first = 15, min_second = 18})
        assert(keyed:size() == 30)
        root = smelt.ui.source('screen', 'root', function()
            return keyed:layout(ui.leaf(a), ui.leaf(b))
        end)
    "#,
    )
    .unwrap();
    paint(&mut app);
    let first = rect(&app, "resize.a");
    assert_eq!(first.width, 30);

    let row = first.y + 3;
    let col = first.x + first.width;
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), col, row);
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        col + 12,
        row,
    );
    app.run_lua_result("assert(smelt.state.persistent('splits'):get('test_view') == nil)")
        .unwrap();
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        col + 12,
        row,
    );
    assert_eq!(rect(&app, "resize.a").width, 42);

    app.run_lua_result(
        r#"
        local saved = smelt.state.persistent('splits')
        assert(saved:get('test_view') == 42, tostring(saved:get('test_view')))
        smelt.settings.splits.test_view = 25
        local reopened = smelt.ui.split('horizontal', {key = 'test_view', size = 40})
        assert(reopened:size() == 42, 'dragged size wins over the configured default')
        local other = smelt.ui.split('horizontal', {key = 'other_view', size = 40})
        assert(other:size() == 40)
        smelt.settings.splits.bad_view = 'wide'
        local fallback = smelt.ui.split('horizontal', {key = 'bad_view', size = 40})
        assert(fallback:size() == 40)
    "#,
    )
    .unwrap();
}

#[test]
fn transcript_user_resize_keeps_viewport_top_content_stable() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(56, 20);
    let before = "before wrapping content ".repeat(6);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: format!("{before}\nANCHOR stay at viewport top\nafter"),
        image_labels: vec![],
        command: false,
        sent_at_ms: None,
    });
    for i in 0..120 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("tail {i}").into(),
        });
    }
    app.render_silent();
    pin_transcript_top_to_line_containing(&mut app, "ANCHOR");

    app.set_terminal_size(96, 20);
    app.render_silent();

    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "viewport top moved to {:?}",
        transcript_viewport_top_line(&app)
    );

    app.set_terminal_size(56, 20);
    app.render_silent();

    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "viewport top moved to {:?}",
        transcript_viewport_top_line(&app)
    );
}

#[test]
fn transcript_resize_keeps_markdown_anchor_visible() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(58, 20);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!(
            "# Heading\n\n{} ANCHOR markdown paragraph {}\n\n- {}\n- tail item",
            "paragraph with `inline code`, **bold text**, and wrap pressure".repeat(5),
            "after anchor content that continues wrapping".repeat(4),
            "list item with enough words to wrap around the viewport".repeat(5),
        )
        .into(),
    });
    for i in 0..120 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("tail {i}").into(),
        });
    }
    app.render_silent();
    pin_transcript_viewport_to_line_containing(&mut app, "ANCHOR");

    app.set_terminal_size(96, 20);
    app.render_silent();
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("ANCHOR")),
        "viewport moved to {:?}",
        transcript_viewport_lines(&app)
    );

    app.set_terminal_size(42, 20);
    app.render_silent();
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("ANCHOR")),
        "viewport moved to {:?}",
        transcript_viewport_lines(&app)
    );
}

#[test]
fn transcript_height_resize_keeps_top_when_cursor_is_lower_in_viewport() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(64, 28);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "ANCHOR pinned top before height resize".into(),
    });
    for i in 0..160 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("tail {i}").into(),
        });
    }
    app.render_silent();
    let anchor_scroll = pin_transcript_top_to_line_containing(&mut app, "ANCHOR");
    move_transcript_cursor_to_row(&mut app, anchor_scroll + 14);
    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "initial viewport top moved to {:?}; lines: {:?}",
        transcript_viewport_top_line(&app),
        transcript_viewport_lines(&app)
    );

    app.set_terminal_size(64, 12);
    app.render_silent();

    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "height resize moved viewport top to {:?}; lines: {:?}",
        transcript_viewport_top_line(&app),
        transcript_viewport_lines(&app)
    );
}

#[test]
fn transcript_width_resize_keeps_top_when_cursor_is_lower_in_viewport() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 28);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!(
            "{} ANCHOR pinned top before width resize {}",
            "leading wrapped text".repeat(4),
            "trailing wrapped text".repeat(8),
        )
        .into(),
    });
    for i in 0..160 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("tail {i}").into(),
        });
    }
    app.render_silent();
    let anchor_scroll = pin_transcript_top_to_line_containing(&mut app, "ANCHOR");
    move_transcript_cursor_to_row(&mut app, anchor_scroll + 16);
    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "initial viewport top moved to {:?}; lines: {:?}",
        transcript_viewport_top_line(&app),
        transcript_viewport_lines(&app)
    );

    app.set_terminal_size(44, 28);
    app.render_silent();

    assert!(
        transcript_viewport_top_line(&app).contains("ANCHOR"),
        "width resize moved viewport top to {:?}; lines: {:?}",
        transcript_viewport_top_line(&app),
        transcript_viewport_lines(&app)
    );
}

fn wrapped_prose_transcript_scrolled_into_the_middle() -> TestApp {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    let words = |idx: usize, part: &str, count: usize| {
        (0..count)
            .map(|word| format!("b{idx:03}{part}{word:03}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    for idx in 0..120 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!(
                "{}\n\n- {}\n- item\n\n{}",
                words(idx, "p", 60),
                words(idx, "l", 40),
                words(idx, "m", 80),
            )
            .into(),
        });
    }
    app.follow_transcript_tail();
    app.render_silent();
    for _ in 0..200 {
        wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    }
    app
}

fn resize_and_render(app: &mut TestApp, width: u16, height: u16) {
    app.feed_one(SourceEvent::Resize { width, height });
    app.render_silent();
}

const ZOOM_STEPS: [(u16, u16); 5] = [(110, 37), (100, 34), (90, 30), (80, 27), (70, 24)];

#[test]
fn transcript_zoom_round_trip_restores_the_viewport() {
    let mut app = wrapped_prose_transcript_scrolled_into_the_middle();
    let before = transcript_viewport_lines(&app);
    assert!(
        !app.transcript_window().is_following_tail(),
        "test needs an unpinned viewport"
    );

    let top_word = before
        .iter()
        .flat_map(|line| line.split_whitespace())
        .next()
        .expect("viewport shows text")
        .to_string();

    for (width, height) in ZOOM_STEPS.into_iter().chain(ZOOM_STEPS.into_iter().rev()) {
        resize_and_render(&mut app, width, height);
        let lines = transcript_viewport_lines(&app);
        assert!(
            lines
                .iter()
                .find(|line| !line.trim().is_empty())
                .is_some_and(|line| line.contains(&top_word)),
            "{width}x{height} moved {top_word} off the top row: {lines:?}"
        );
    }
    resize_and_render(&mut app, 120, 40);

    assert_eq!(transcript_viewport_lines(&app), before);
}

#[test]
fn transcript_resize_after_scrolling_anchors_the_new_position() {
    let mut app = wrapped_prose_transcript_scrolled_into_the_middle();
    resize_and_render(&mut app, 90, 30);
    for _ in 0..20 {
        wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    }
    let before = transcript_viewport_lines(&app);

    resize_and_render(&mut app, 70, 24);
    resize_and_render(&mut app, 90, 30);

    assert_eq!(transcript_viewport_lines(&app), before);
}

/// Prose, a capped thinking peek, capped tool output, an image and capped
/// exec output, repeated, with the viewport scrolled to the tail.
fn mixed_transcript_with_caps_and_images(image: &std::path::Path) -> TestApp {
    use smelt_transcript::transcript_model::Block;

    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    app.start_turn(42);
    for idx in 0..4u64 {
        app.push_transcript_block(Block::Text {
            content: format!(
                "para{idx} {}\n\n- item{idx} {}\n- second\n\n```rust\nfn f{idx}() {{}}\n```",
                "lorem ipsum dolor ".repeat(12),
                "sit amet ".repeat(10),
            )
            .into(),
        });
        app.push_transcript_block(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: format!("think{idx} {}", "reasoning step ".repeat(60)).into(),
        });
        let output = (0..80)
            .map(|line| format!("out{idx}-{line} word word word\n"))
            .collect::<String>();
        let call_id = format!("bash-{idx}");
        let invocation_id = app.tool_started(&call_id, "bash", std::collections::HashMap::new());
        app.tool_finished(
            invocation_id,
            call_id,
            protocol::ToolOutcome::new(output, false, None),
            Some(1),
        );
        display_tool(
            &mut app,
            100 + idx,
            "show_image",
            &[("file_path", serde_json::json!(image.to_string_lossy()))],
        );
        app.push_transcript_block(Block::Exec {
            command: format!("echo {idx}"),
            output: (0..40)
                .map(|line| format!("exec{idx}-{line}\n"))
                .collect::<String>()
                .into(),
        });
    }
    app.follow_transcript_tail();
    app.render_silent();
    app
}

#[test]
fn transcript_zoom_round_trip_restores_capped_blocks_and_images() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = mixed_transcript_with_caps_and_images(&save_swatch(dir.path()));
    for depth in (3..600).step_by(3) {
        if app.transcript_window().scroll_top() == 0 {
            return;
        }
        for _ in 0..3 {
            wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        }
        let before = transcript_viewport_lines(&app);

        for (width, height) in ZOOM_STEPS.into_iter().chain(ZOOM_STEPS.into_iter().rev()) {
            resize_and_render(&mut app, width, height);
        }
        resize_and_render(&mut app, 120, 40);

        assert_eq!(
            transcript_viewport_lines(&app),
            before,
            "zoom moved the viewport {depth} wheel steps from the tail"
        );
    }
    panic!("wheel scrolling never reached the top of the transcript");
}

#[test]
fn transcript_height_growth_while_blocks_load_keeps_the_visible_rows() {
    let mut app = TestApp::builder().build();
    app.install_sparse_transcript_scroll_fixture(150, 120, 40);
    for _ in 0..40 {
        wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    }
    resize_and_render(&mut app, 120, 24);
    let before = transcript_viewport_lines(&app);

    app.feed_one(SourceEvent::Resize {
        width: 120,
        height: 40,
    });
    app.render_unsettled_silent();
    app.render_silent();

    let after = transcript_viewport_lines(&app);
    assert_eq!(after[..before.len()], before[..]);
}
