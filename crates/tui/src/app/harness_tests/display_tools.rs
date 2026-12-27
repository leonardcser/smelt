use super::*;
use protocol::TurnEvent;

/// Runs the real `show_image` tool on `path` and feeds its result back as the
/// engine would. Returns the app and the model-facing result text.
fn run_show_image(path: &std::path::Path) -> (TestApp, String) {
    let app = TestApp::builder().build();
    run_display_tool(
        app,
        "show_image",
        &[("file_path", serde_json::json!(path.to_string_lossy()))],
    )
}

/// Runs the real tool `tool_name` with `args` and feeds its result back as the
/// engine would. Returns the app and the model-facing result text.
pub(super) fn run_display_tool(
    mut app: TestApp,
    tool_name: &str,
    args: &[(&str, serde_json::Value)],
) -> (TestApp, String) {
    app.set_terminal_size(80, 30);
    app.start_turn(42);
    let content = display_tool(&mut app, 1, tool_name, args);
    (app, content)
}

/// Runs the real tool `tool_name` as invocation `id` of the active turn and
/// feeds its result back as the engine would. Returns the model-facing text.
pub(super) fn display_tool(
    app: &mut TestApp,
    id: u64,
    tool_name: &str,
    args: &[(&str, serde_json::Value)],
) -> String {
    let invocation_id = protocol::InvocationId::new(id);
    let call_id = format!("show-{id}");
    let args: std::collections::HashMap<String, serde_json::Value> = args
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: tool_name.into(),
            args: args.clone(),
            called_at_ms: 0,
        },
    )));
    app.clear_actions();
    app.feed_one(SourceEvent::engine(EngineEvent::ToolDispatch {
        invocation_id,
        request_id: id,
        call_id: call_id.clone(),
        tool_name: tool_name.into(),
        args,
    }));
    app.wait_for_tool_result(&call_id);
    let result = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        })
        .expect("tool result");
    let content = result.content.clone();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: tool_name.into(),
            invocation_id,
            call_id,
            result,
            elapsed_ms: Some(1),
        },
    )));
    content
}

fn half_block_rows(frame: &str) -> usize {
    frame.lines().filter(|line| line.contains('▀')).count()
}

pub(super) fn save_swatch(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("swatch.png");
    image::RgbaImage::from_pixel(64, 128, image::Rgba([200, 30, 30, 255]))
        .save(&path)
        .unwrap();
    path
}

#[test]
fn show_image_tool_draws_half_blocks_without_graphics_support() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let (mut app, content) = run_show_image(&path);
    assert!(content.starts_with("displayed "), "{content}");
    let frame = app.render_to_frame().text();
    assert_eq!(half_block_rows(&frame), 8, "{frame}");
}

#[test]
fn image_viewer_uses_kitty_for_large_viewports() {
    use smelt_term::kitty::{set_cell_pixels, set_detected};
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let (mut app, _) = run_show_image(&path);
    set_detected(true);
    set_cell_pixels(Some((16, 32)));
    app.set_terminal_size(180, 80);
    app.render_silent();
    app.focus_transcript();
    let lines = transcript_buffer_lines(&app, 80);
    let inside = lines
        .iter()
        .position(|line| line.contains('\u{10eeee}'))
        .unwrap();
    move_transcript_cursor_to_row(&mut app, inside as _);
    app.press(KeyCode::Enter);
    let expanded = app.render_to_frame().text();
    app.press(KeyCode::Char('+'));
    let zoomed = app.render_to_frame().text();
    set_cell_pixels(None);
    set_detected(false);
    for frame in [expanded, zoomed] {
        assert!(frame.contains(".png · "), "{frame}");
        assert!(frame.contains('\u{10eeee}'));
        assert_eq!(half_block_rows(&frame), 0);
    }
}

#[test]
fn image_viewer_ctrl_wheel_keeps_off_center_marker_under_pointer() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("marker.png");
    // At fit, the 78x27 image area shows 4x8 pixels per cell. A small
    // opaque marker on transparent pixels makes drift on either axis visible.
    let (column, row) = (16, 6);
    image::RgbaImage::from_fn(312, 216, |x, y| {
        let marker = (56..68).contains(&x) && (38..50).contains(&y);
        image::Rgba([255, 0, 0, if marker { 255 } else { 0 }])
    })
    .save(&path)
    .unwrap();
    let (mut app, _) = run_show_image(&path);
    app.render_silent();
    app.focus_transcript();
    move_transcript_cursor_to_row(&mut app, 0);
    app.press(KeyCode::Enter);
    let before = app.render_to_frame();
    let marker = before.style_at(column, row).unwrap();
    assert_ne!(marker.fg, before.style_at(40, 15).unwrap().fg);
    for (kind, expected) in [
        (MouseEventKind::ScrollUp, "· 125% ─"),
        (MouseEventKind::ScrollUp, "· 156% ─"),
        (MouseEventKind::ScrollDown, "· 125% ─"),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::CONTROL,
        })));
        let frame = app.render_to_frame();
        assert!(frame.text().contains(expected), "{}", frame.text());
        assert_eq!(frame.style_at(column, row).unwrap().fg, marker.fg);
    }
}

#[test]
fn image_viewer_expands_saved_snapshot_and_restores_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let (mut app, _) = run_show_image(&path);
    std::fs::remove_file(path).unwrap();
    let frame = app.render_to_frame().text();
    app.focus_transcript();
    let lines = transcript_buffer_lines(&app, 30);
    let inside = lines.iter().position(|line| line.contains('▀')).unwrap();
    move_transcript_cursor_to_row(&mut app, inside as _);
    app.press(KeyCode::Enter);
    let expanded = app.render_to_frame().text();
    assert!(expanded.contains("· 100% ─"), "{expanded}");
    assert!(
        half_block_rows(&expanded) > half_block_rows(&frame),
        "{expanded}"
    );
    app.press(KeyCode::Char('+'));
    let zoomed = app.render_to_frame().text();
    assert!(zoomed.contains("· 125% ─"), "{zoomed}");
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind::*};
    for (kind, modifiers, expected) in [
        (ScrollDown, KeyModifiers::NONE, "· 125% ─"),
        (ScrollLeft, KeyModifiers::NONE, "· 125% ─"),
        (ScrollDown, KeyModifiers::CONTROL, "· 100% ─"),
        (ScrollUp, KeyModifiers::CONTROL, "· 125% ─"),
        (Down(MouseButton::Left), KeyModifiers::NONE, "· 125% ─"),
        (Up(MouseButton::Left), KeyModifiers::NONE, "· 125% ─"),
        (Down(MouseButton::Left), KeyModifiers::NONE, "· 100% ─"),
        (Up(MouseButton::Left), KeyModifiers::NONE, "· 100% ─"),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            column: 40,
            row: 15,
            modifiers,
        })));
        let frame = app.render_to_frame().text();
        assert!(frame.contains(expected), "{frame}");
    }
    app.press(KeyCode::Esc);
    let closed = app.render_to_frame().text();
    assert_eq!(
        half_block_rows(&closed),
        half_block_rows(&frame),
        "{closed}"
    );
    app.focus_transcript();
    let lines = transcript_buffer_lines(&app, 30);
    let inside = lines.iter().position(|line| line.contains('▀')).unwrap();
    move_transcript_cursor_to_row(&mut app, inside as _);
    app.press(KeyCode::Enter);
    let reopened = app.render_to_frame().text();
    assert!(reopened.contains("· 100% ─"), "{reopened}");
}

#[test]
fn tool_image_opens_full_screen_named_after_its_file() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("my shot.png");
    std::fs::rename(save_swatch(dir.path()), &path).unwrap();
    let (mut app, _) = run_display_tool(
        TestApp::builder().with_vim(true).build(),
        "show_image",
        &[("file_path", serde_json::json!(path.to_string_lossy()))],
    );
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    for open in ["enter", "gf", "ctrl+click"] {
        let frame = app.render_to_frame().text();
        let row = frame.lines().position(|line| line.contains('▀')).unwrap();
        match open {
            "ctrl+click" => {
                for kind in [
                    MouseEventKind::Down(MouseButton::Left),
                    MouseEventKind::Up(MouseButton::Left),
                ] {
                    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                        kind,
                        column: 4,
                        row: row as u16,
                        modifiers: KeyModifiers::CONTROL,
                    })));
                }
            }
            keys => {
                move_transcript_cursor_to_row(&mut app, row as _);
                match keys {
                    "enter" => app.press(KeyCode::Enter),
                    keys => app.type_text(keys),
                };
            }
        }
        let frame = app.render_to_frame().text();
        assert!(frame.contains(" my shot.png · 100% ─"), "{open}: {frame}");
        app.press(KeyCode::Esc);
    }
}

#[test]
fn image_the_model_read_opens_full_screen_alone_and_in_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let args = [("file_path", serde_json::json!(path.to_string_lossy()))];
    let (mut app, content) = run_display_tool(TestApp::builder().build(), "read_file", &args);
    assert!(content.starts_with("image file attached"), "{content}");
    let open = |app: &mut TestApp| {
        app.render_silent();
        app.focus_transcript();
        let lines = transcript_buffer_lines(app, 30);
        let row = lines
            .iter()
            .rposition(|line| line.contains("swatch.png"))
            .unwrap_or_else(|| panic!("{lines:?}"));
        move_transcript_cursor_to_row(app, row as _);
        app.press(KeyCode::Enter);
        app.render_to_frame().text()
    };
    let frame = open(&mut app);
    assert!(frame.contains(VIEWER_TITLE), "{frame}");
    assert!(half_block_rows(&frame) > 0, "{frame}");
    app.press(KeyCode::Esc);

    display_tool(&mut app, 2, "read_file", &args);
    let unfolded = open(&mut app);
    assert!(!unfolded.contains(VIEWER_TITLE), "{unfolded}");
    let frame = open(&mut app);
    assert!(frame.contains(VIEWER_TITLE), "{frame}");
}

#[test]
fn full_output_opens_for_one_call_of_an_unfolded_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 30);
    app.start_turn(42);
    for (id, name) in [(1, "one"), (2, "two")] {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("text of {name}")).unwrap();
        let args = [("file_path", serde_json::json!(path.to_string_lossy()))];
        display_tool(&mut app, id, "read_file", &args);
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    move_transcript_cursor_to_row(&mut app, 0);
    app.press(KeyCode::Enter);
    app.render_silent();
    let lines = transcript_buffer_lines(&app, 30);
    let row = lines
        .iter()
        .position(|line| line.ends_with("/two") || line.contains("/two "))
        .unwrap();
    move_transcript_cursor_to_row(&mut app, row as _);
    app.type_text("O");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("text of two"), "{frame}");
    assert!(!frame.contains("text of one"), "{frame}");
}

#[test]
fn image_beside_text_opens_from_its_label_while_the_text_folds() {
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(64, 128, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let image = protocol::ToolAttachment::new(
        protocol::ToolAttachmentModality::Image,
        "image/png",
        protocol::image::data_url_from_bytes(&png, "image/png"),
        None,
    )
    .unwrap();
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 30);
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: "shot".into(),
            tool_name: "browser_shot".into(),
            args: Default::default(),
            called_at_ms: 0,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "browser_shot".into(),
            invocation_id,
            call_id: "shot".into(),
            result: protocol::ToolOutcome {
                attachments: vec![image],
                ..protocol::ToolOutcome::ok("page loaded\ntitle: smelt")
            },
            elapsed_ms: Some(1),
        },
    )));
    app.render_silent();
    app.focus_transcript();
    let enter_on = |app: &mut TestApp, text: &str| {
        let lines = transcript_buffer_lines(app, 30);
        let row = lines
            .iter()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in {lines:?}"));
        move_transcript_cursor_to_row(app, row as _);
        app.press(KeyCode::Enter);
        app.render_to_frame().text()
    };
    if !app.render_to_frame().text().contains("[view image]") {
        enter_on(&mut app, "browser_shot");
    }
    let frame = enter_on(&mut app, "[view image]");
    assert!(frame.contains("image · 100% ─"), "{frame}");
    app.press(KeyCode::Esc);
    app.render_silent();
    let folded = enter_on(&mut app, "browser_shot");
    assert!(!folded.contains("[view image]"), "{folded}");
    assert!(!folded.contains("100% ─"), "{folded}");
}

#[test]
fn image_viewer_shows_detail_the_inline_picture_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("swatch.png");
    // One-pixel columns blur to grey in the 2048-pixel inline copy.
    image::RgbImage::from_fn(4096, 1100, |x, _| image::Rgb([(x % 2 * 255) as u8; 3]))
        .save(&path)
        .unwrap();
    let (mut app, _) = run_show_image(&path);
    std::fs::remove_file(path).unwrap();
    // Wide enough for about one image pixel per cell at full zoom.
    app.set_terminal_size(200, 30);
    app.render_silent();
    app.focus_transcript();
    move_transcript_cursor_to_row(&mut app, 0);
    app.press(KeyCode::Enter);
    app.render_silent();
    for _ in 0..13 {
        app.press(KeyCode::Char('+'));
    }
    let frame = app.render_to_frame();
    assert!(frame.text().contains("· 1600% ─"), "{}", frame.text());
    let greys: Vec<u8> = (10..70)
        .filter_map(|column| match frame.style_at(column, 15)?.fg? {
            smelt_edit::Color::Rgb { r, .. } => Some(r),
            _ => None,
        })
        .collect();
    let (min, max) = (greys.iter().min().unwrap(), greys.iter().max().unwrap());
    assert!(max - min > 100, "{greys:?}");
}

/// A prompt with `look`, an attached image and `here`, the caret on the image.
fn app_with_prompt_image(vim: bool) -> TestApp {
    let mut app = TestApp::builder().with_vim(vim).build();
    if vim {
        app.press(KeyCode::Char('i'));
    }
    app.type_text("look ");
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(64, 128, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    app.insert_image_attachment(
        "swatch.png".into(),
        protocol::image::data_url_from_bytes(&png, "image/png"),
    );
    app.type_text(" here");
    for _ in 0.." here".len() + 1 {
        app.press(KeyCode::Left);
    }
    app.render_silent();
    app
}

const VIEWER_TITLE: &str = "swatch.png · 100% ─";

#[test]
fn prompt_image_opens_full_screen_with_gf_and_keeps_the_draft() {
    let mut app = app_with_prompt_image(true);
    app.press(KeyCode::Esc);
    // Leaving Insert mode moves the caret back onto the space.
    app.type_text("gf");
    assert!(!app.render_to_frame().text().contains(VIEWER_TITLE));
    app.type_text("l");
    let (source, cursor) = (app.prompt_source(), app.prompt_cpos());
    app.type_text("gf");
    let frame = app.render_to_frame().text();
    assert!(frame.contains(VIEWER_TITLE), "{frame}");
    app.press(KeyCode::Esc);
    assert!(!app.render_to_frame().text().contains(VIEWER_TITLE));
    assert_eq!((app.prompt_source(), app.prompt_cpos()), (source, cursor));
    app.type_text("x");
    assert_eq!(app.prompt_attachment_count(), 0, "the prompt has focus");
}

#[test]
fn ctrl_click_opens_prompt_image_anywhere_on_its_label() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let label = "[swatch.png]";
    for (offset, modifiers, opens) in [
        (0, KeyModifiers::CONTROL, true),
        (label.len() - 1, KeyModifiers::CONTROL, true),
        (label.len() + 1, KeyModifiers::CONTROL, false),
        (0, KeyModifiers::NONE, false),
    ] {
        let mut app = app_with_prompt_image(false);
        let frame = app.render_to_frame().text();
        let (row, column) = frame
            .lines()
            .enumerate()
            .find_map(|(row, line)| {
                let byte = line.find(label)?;
                Some((row, line[..byte].chars().count() + offset))
            })
            .unwrap();
        let source = app.prompt_source();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                kind,
                column: column as u16,
                row: row as u16,
                modifiers,
            })));
        }
        let frame = app.render_to_frame().text();
        assert_eq!(frame.contains(VIEWER_TITLE), opens, "{offset}: {frame}");
        assert_eq!(app.prompt_source(), source);
    }
}

#[test]
fn sent_image_opens_from_its_label_in_the_transcript() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = TestApp::builder().with_vim(true).build();
    app.press(KeyCode::Char('i'));
    app.type_text("literal [clipboard.png] then ");
    for (name, rgb) in [
        ("clipboard.png", [200, 30, 30]),
        ("clipboard.png", [30, 30, 200]),
        ("copy.png", [200, 30, 30]),
    ] {
        let mut png = Vec::new();
        image::RgbImage::from_pixel(64, 64, image::Rgb(rgb))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        app.insert_image_attachment(
            name.into(),
            protocol::image::data_url_from_bytes(&png, "image/png"),
        );
        app.type_text(" ");
    }
    app.press(KeyCode::Enter);
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    let text = app.render_to_frame().text();
    let (row, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("literal"))
        .unwrap();
    let columns: Vec<_> = line
        .match_indices("[c")
        .map(|(at, _)| line[..at].chars().count() as u16 + 3)
        .collect();
    let click = |app: &mut TestApp, column, modifiers| {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                kind,
                column,
                row: row as u16,
                modifiers,
            })));
        }
    };
    let red = smelt_edit::Color::Rgb {
        r: 200,
        g: 30,
        b: 30,
    };
    let blue = smelt_edit::Color::Rgb {
        r: 30,
        g: 30,
        b: 200,
    };
    for (column, expected) in [
        (columns[0], None),
        (columns[1], Some(("clipboard.png", red))),
        (columns[2], Some(("clipboard.png", blue))),
        (columns[3], Some(("copy.png", red))),
    ] {
        for open in ["enter", "gf", "ctrl+click"] {
            match open {
                "ctrl+click" => click(&mut app, column, KeyModifiers::CONTROL),
                keys => {
                    click(&mut app, column, KeyModifiers::NONE);
                    app.render_silent();
                    if keys == "enter" {
                        app.press(KeyCode::Enter);
                    } else {
                        app.type_text(keys);
                    }
                }
            }
            wait_until(&mut app, "the image to load", |app| {
                !app.render_to_frame().text().contains("loading image")
            });
            let frame = app.render_to_frame();
            let shown = ["clipboard.png", "copy.png"]
                .into_iter()
                .find(|name| frame.text().contains(&format!(" {name} · 100% ─")))
                .map(|name| (name, frame.style_at(40, 15).unwrap().fg.unwrap()));
            assert_eq!(shown, expected, "{open}: {}", frame.text());
            if shown.is_some() {
                app.press(KeyCode::Esc);
                app.render_silent();
            }
        }
    }
}

#[test]
fn enter_on_prompt_image_submits() {
    for vim in [false, true] {
        let mut app = app_with_prompt_image(vim);
        if vim {
            app.press(KeyCode::Esc);
            app.type_text("l");
        }
        app.press(KeyCode::Enter);
        assert_eq!(app.prompt_source(), "", "vim {vim}");
        assert!(!app.render_to_frame().text().contains(VIEWER_TITLE));
    }
}

#[test]
fn show_image_tool_keeps_showing_the_image_after_the_file_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let (mut app, _) = run_show_image(&path);
    app.render_to_frame();
    drop(dir);
    assert!(!path.exists());
    // A resize lays the transcript out again from scratch.
    app.set_terminal_size(70, 30);
    let frame = app.render_to_frame().text();
    assert_eq!(half_block_rows(&frame), 8, "{frame}");
}

#[test]
fn show_image_tool_reports_files_it_cannot_decode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.png");
    std::fs::write(&path, "not an image").unwrap();
    let (_, content) = run_show_image(&path);
    assert!(content.starts_with("cannot display"), "{content}");
}

#[test]
fn plot_stacks_series_only_on_a_shared_axis() {
    use serde_json::json;
    for (second_x, expected) in [
        (json!([]), "shown to the user"),
        (json!([1, 3]), "shown to the user"),
        (json!([1]), "series[2].x and series[2].y differ in length"),
        (json!([1, 4]), "stacked series must share x-values"),
    ] {
        let mut app = TestApp::builder().build();
        assert!(app.run_session_lua("require('smelt.plugins.plot')").is_ok());
        let (_, content) = run_display_tool(
            app,
            "plot",
            &[
                ("kind", json!("area")),
                (
                    "series",
                    json!([
                        {"x": [1, 3], "y": [1, 2]}, {"x": second_x, "y": [3, 4]}
                    ]),
                ),
            ],
        );
        assert_eq!(content, expected);
    }
}

#[test]
fn plot_rejects_misleading_area_and_unrenderable_scales() {
    use serde_json::json;
    for (kind, y, reason) in [
        ("area", json!([-1, 2]), "nonnegative"),
        ("line", json!([-1e308, 1e308]), "rescale"),
    ] {
        let mut app = TestApp::builder().build();
        assert!(app.run_session_lua("require('smelt.plugins.plot')").is_ok());
        let (_, content) = run_display_tool(
            app,
            "plot",
            &[("kind", json!(kind)), ("series", json!([{"y": y}]))],
        );
        assert!(content.contains(reason), "{content}");
    }
}

#[test]
fn plot_histogram_keeps_right_endpoint_in_narrow_pane() {
    use serde_json::json;
    let mut app = TestApp::builder().build();
    assert!(app.run_config_lua("require('smelt.plugins.plot')").is_ok());
    let (mut app, content) = run_display_tool(
        app,
        "plot",
        &[
            ("kind", json!("histogram")),
            ("values", json!([0, 99, 99])),
            ("bins", json!(50)),
            ("height", json!(4)),
        ],
    );
    assert_eq!(content, "shown to the user");
    app.set_terminal_size(28, 22);
    let frame = app.render_to_frame().text();
    assert!(
        frame
            .lines()
            .any(|line| line.trim_start().starts_with('0') && line.trim_end().ends_with("99")),
        "{frame}"
    );
}

fn run_show_ansi(args: &[(&str, serde_json::Value)]) -> (TestApp, String) {
    let mut app = TestApp::builder().build();
    app.run_config_lua("require('smelt.plugins.show_ansi')")
        .unwrap();
    run_display_tool(app, "show_ansi", args)
}

#[test]
fn show_ansi_tool_turns_hand_written_escapes_into_color() {
    let (mut app, content) = run_show_ansi(&[(
        "text",
        serde_json::json!("\\e[31mred\\e[0m \\033[32mgreen\\033[0m \\x1b[34mblue\\x1b[0m"),
    )]);
    assert_eq!(content, "shown to the user");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("  red green blue"), "{frame}");
    assert!(!frame.contains("[31m"), "{frame}");
}

#[test]
fn show_ansi_tool_prefers_inline_text_over_path() {
    for path in ["", "/dev/null"] {
        let (mut app, content) = run_show_ansi(&[
            ("path", serde_json::json!(path)),
            ("text", serde_json::json!("\\e[31minline\\e[0m")),
        ]);
        assert_eq!(content, "shown to the user");
        let frame = app.render_to_frame().text();
        assert!(frame.contains("  inline"), "{frame}");
        assert!(!frame.contains("/dev/null"), "{frame}");
    }
}

#[test]
fn show_ansi_tool_shows_a_file_as_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.ansi");
    std::fs::write(&path, "\x1b[1mbuild\x1b[0m ok\nC:\\escape\n").unwrap();
    let args = [
        ("path", serde_json::json!(path)),
        ("text", serde_json::json!("")),
    ];
    for input in [&args[..1], &args[..]] {
        let (mut app, content) = run_show_ansi(input);
        assert_eq!(content, "shown to the user");
        let frame = app.render_to_frame().text();
        assert!(frame.contains("  build ok"), "{frame}");
        assert!(frame.contains("  C:\\escape"), "{frame}");
    }
}

#[test]
fn show_ansi_tool_rejects_calls_with_nothing_to_show() {
    let (_, content) = run_show_ansi(&[("text", serde_json::json!(""))]);
    assert!(content.starts_with("nothing to show"), "{content}");
}

/// Runs `show_progress` with a script that prints `first`, waits for the gate
/// and prints `then`. Checks that the frame shows each list of texts in turn.
#[cfg(unix)]
fn check_progress(first: &str, shows_first: &[&str], then: &str, shows_then: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let command = format!(
        "printf '{first}'; until [ -e '{}' ]; do sleep 0.02; done; printf '{then}'; exit 3",
        gate.display()
    );
    let mut app = TestApp::builder().build();
    app.run_config_lua("require('smelt.plugins.progress')")
        .unwrap();
    let (mut app, content) = run_display_tool(
        app,
        "show_progress",
        &[
            ("title", serde_json::json!("Convert pages")),
            ("command", serde_json::json!(command)),
        ],
    );
    assert!(
        content.starts_with("started background process"),
        "{content}"
    );
    let wait_for = |app: &mut TestApp, texts: &[&str]| {
        app.wait_until("the progress to show", |app| {
            let frame = app.advance_animation(500).text();
            app.tick_timers();
            app.tick_signals();
            texts.iter().all(|text| frame.contains(text))
        });
    };
    wait_for(&mut app, shows_first);
    std::fs::write(&gate, "").unwrap();
    wait_for(&mut app, shows_then);
}

#[cfg(unix)]
#[test]
fn show_progress_follows_its_command_after_the_call_returns() {
    check_progress(
        r"[1/4] first\nno numbers here\n",
        &["Convert pages", " 25%  1/4", "  first"],
        r"10%% old\r75%% third part\n",
        &[" 75%", "  third part"],
    );
}

#[cfg(unix)]
#[test]
fn show_progress_moves_each_named_bar_on_its_own() {
    check_progress(
        r"part 1/2: 1/4 a\nb: 10%%\n",
        &["  part 1/2  ", " 25%  1/4", "  b  ", " 10%"],
        r"b: 60%% late\nc: [3/4] new\n",
        &[" 25%  1/4", " 60%", "late", "  c  ", " 75%  3/4", "new"],
    );
}
