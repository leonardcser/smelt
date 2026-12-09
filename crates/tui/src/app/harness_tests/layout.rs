use super::*;

#[test]
fn lua_layout_is_applied_before_first_render() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r#"
            local top = smelt.prompt.top.win:rect()
            local transcript = smelt.transcript.win:rect()
            assert(top ~= nil, "prompt top bar has layout rect before first render")
            assert(transcript ~= nil, "transcript has layout rect before first render")
            assert(top.y > transcript.y, "top bar is below transcript")
        "#,
    )
    .expect("Lua layout is available before first render");
}

#[test]
fn empty_banner_returns_to_startup_position_after_resize_round_trip() {
    fn banner_label_rect(app: &TestApp) -> crate::smelt_edit::Rect {
        let win = app
            .ui_probe()
            .named_win("smelt.banner.label.win")
            .expect("banner label window");
        app.ui_probe()
            .win(win)
            .and_then(|win| win.viewport.map(|vp| vp.rect))
            .expect("banner label viewport")
    }

    fn paint_and_emit_resize(app: &mut TestApp) {
        app.render_silent();
        app.dispatch_ui_window_events(false);
    }

    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.fire_launch_ready();

    let startup = banner_label_rect(&app);

    app.set_terminal_size(100, 30);
    paint_and_emit_resize(&mut app);
    app.set_terminal_size(80, 24);
    paint_and_emit_resize(&mut app);

    assert_eq!(banner_label_rect(&app), startup);
}

#[test]
fn empty_banner_stays_inside_transcript_when_prompt_grows() {
    fn rects_intersect(a: crate::smelt_edit::Rect, b: crate::smelt_edit::Rect) -> bool {
        a.x < b.right() && a.right() > b.x && a.y < b.bottom() && a.bottom() > b.y
    }

    fn banner_label_rect(app: &TestApp) -> crate::smelt_edit::Rect {
        let win = app
            .ui_probe()
            .named_win("smelt.banner.label.win")
            .expect("banner label window");
        app.ui_probe()
            .win(win)
            .and_then(|win| win.viewport.map(|vp| vp.rect))
            .expect("banner label viewport")
    }

    fn paint_and_emit_resize(app: &mut TestApp) {
        app.render_silent();
        app.dispatch_ui_window_events(false);
    }

    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.fire_launch_ready();

    app.type_text("one\ntwo\nthree\nfour\nfive\nsix");
    paint_and_emit_resize(&mut app);

    let label = banner_label_rect(&app);
    let transcript = app
        .ui_probe()
        .split_rect(crate::app::TRANSCRIPT_WIN)
        .expect("transcript rect");
    let prompt = app
        .ui_probe()
        .split_rect(crate::app::PROMPT_WIN)
        .expect("prompt rect");

    assert!(
        label.y >= transcript.y && label.bottom() <= transcript.bottom(),
        "banner label should stay inside transcript: label={label:?} transcript={transcript:?}"
    );
    assert!(
        !rects_intersect(label, prompt),
        "banner label must not overlap prompt: label={label:?} prompt={prompt:?}"
    );
}

#[test]
fn win_rect_prefers_current_layout_after_resize_before_paint() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.render_silent();

    app.set_terminal_size(100, 30);
    let expected = app
        .ui_probe()
        .split_rect(crate::app::TRANSCRIPT_WIN)
        .expect("transcript split rect after resize");

    let lua = format!(
        r#"
            local r = smelt.transcript.win:rect()
            assert(r ~= nil, "transcript rect")
            assert(r.x == {x}, "x " .. tostring(r.x))
            assert(r.y == {y}, "y " .. tostring(r.y))
            assert(r.width == {width}, "width " .. tostring(r.width))
            assert(r.height == {height}, "height " .. tostring(r.height))
        "#,
        x = expected.x,
        y = expected.y,
        width = expected.width,
        height = expected.height,
    );
    assert!(app.run_lua(&lua));
}
