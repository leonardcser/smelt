use super::transcript_scroll::{long_transcript_app, previous_user_before, transcript_app_of};
use super::*;
use crate::app::transcript_scroll::TranscriptViewportAnchor;
use smelt_edit::RowIndex;

fn first_transcript_action_position(
    app: &mut TestApp,
) -> (smelt_edit::DocPosition, smelt_core::buffer::SpanAction) {
    let total_rows = app.transcript_total_rows();
    for row in 0..total_rows {
        let display_rows = app.transcript_rows_and_breaks_range(row, 1);
        let Some(display_row) = display_rows.rows.into_iter().next() else {
            continue;
        };
        let Some(action) = display_row.actions.into_iter().next() else {
            continue;
        };
        let byte_col = smelt_edit::text::cell_to_byte(&display_row.text, action.cell_start);
        return (smelt_edit::DocPosition { row, byte_col }, action.action);
    }
    panic!("transcript did not expose any display action");
}

#[test]
fn short_transcript_display_document_surfaces_actions() {
    let url = "https://example.test/short";
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("short [link]({url})").into(),
    });
    app.render_silent();
    assert!(
        app.transcript_window().materialized_rows.is_none(),
        "short transcript should exercise the normal-buffer document path"
    );

    let (pos, action) = first_transcript_action_position(&mut app);
    assert_eq!(
        action,
        smelt_core::buffer::SpanAction::OpenUrl(url.to_string())
    );
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, pos),
        Some(smelt_core::buffer::SpanAction::OpenUrl(url.to_string()))
    );
}

#[test]
fn row_backed_transcript_display_document_surfaces_actions() {
    let url = "https://example.test/row-backed";
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("head [link]({url})").into(),
    });
    for i in 0..120 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("tail {i}").into(),
        });
    }
    app.render_silent();
    assert!(
        app.transcript_window().materialized_rows.is_some(),
        "large transcript should exercise the row-backed document path"
    );

    let (pos, action) = first_transcript_action_position(&mut app);
    assert_eq!(
        action,
        smelt_core::buffer::SpanAction::OpenUrl(url.to_string())
    );
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, pos),
        Some(smelt_core::buffer::SpanAction::OpenUrl(url.to_string()))
    );
}

fn transcript_text_position(app: &mut TestApp, needle: &str) -> smelt_edit::DocPosition {
    for row in 0..app.transcript_total_rows() {
        let display_rows = app.transcript_rows_and_breaks_range(row, 1);
        let Some(display_row) = display_rows.rows.into_iter().next() else {
            continue;
        };
        if let Some(byte_col) = display_row.text.find(needle) {
            return smelt_edit::DocPosition { row, byte_col };
        }
    }
    panic!("transcript does not show {needle:?}");
}

#[test]
fn transcript_plain_text_paths_and_urls_open_from_any_block() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("some/deeply/nested/directory/for/wrapping");
    std::fs::create_dir_all(&nested).unwrap();
    let file = nested.join("target.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let path = file.display().to_string();

    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(40, 30);
    assert!(app.run_lua("smelt.settings.transcript = { view = { tools = { bash = 'expanded' } } }"));
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("See {path}:7, or https://example.test/docs.").into(),
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::ToolCall {
        call_id: "bash-1".into(),
        name: "bash".into(),
        summary: protocol::StyledLines::from_plain(format!("cat \"{path}\"")),
        args: std::collections::HashMap::from([(
            "command".to_string(),
            serde_json::json!(format!("cat \"{path}\"")),
        )])
        .into(),
    });
    app.render_silent();

    let open = |line| smelt_core::buffer::SpanAction::OpenFile {
        path: file.clone(),
        line,
        col: None,
    };
    let prose_path = transcript_text_position(&mut app, "/some/deeply");
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, prose_path),
        Some(open(Some(7)))
    );
    let wrapped_tail = transcript_text_position(&mut app, "target.rs:7,");
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, wrapped_tail),
        Some(open(Some(7)))
    );
    let url = transcript_text_position(&mut app, "https://");
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, url),
        Some(smelt_core::buffer::SpanAction::OpenUrl(
            "https://example.test/docs".into()
        ))
    );
    let header = transcript_text_position(&mut app, "cat ");
    for header_path in [
        smelt_edit::DocPosition {
            byte_col: header.byte_col + 5,
            ..header
        },
        transcript_text_position(&mut app, "s\""),
    ] {
        assert_eq!(
            app.document_action_at(crate::app::TRANSCRIPT_WIN, header_path),
            Some(open(None))
        );
    }
    assert_eq!(
        app.document_action_at(crate::app::TRANSCRIPT_WIN, header),
        None
    );
}

#[test]
fn transcript_vim_gg_g_and_count_g_use_row_document() {
    let mut app = row_document_transcript_app(100, true);
    let total_rows = transcript_total_rows(&app);
    assert!(total_rows > 40, "test transcript should be row-backed");

    app.type_char('g');
    app.type_char('g');
    assert_eq!(transcript_row_cursor_row(&app), 0);

    app.type_char('G');
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), total_rows - 1);
    assert!(
        app.transcript_window().following_tail,
        "vim G should enter transcript tail-follow mode"
    );

    app.type_char('2');
    app.type_char('5');
    app.type_char('G');
    assert_eq!(transcript_row_cursor_row(&app), 24);
}

#[test]
fn transcript_h_and_l_move_row_cursor_horizontally() {
    let mut app = row_document_transcript_app(100, true);
    let materialized_head = transcript_buffer_lines(&app, 1).pop().unwrap_or_default();

    app.type_char('g');
    app.type_char('g');

    let start = app.transcript_window().row_cursor.unwrap();
    assert_eq!(start.row, 0);
    let row = app
        .transcript_rows_and_breaks_range(start.row, 1)
        .into_text_rows()
        .pop()
        .expect("absolute transcript row");
    assert_ne!(row, materialized_head, "row 0 must be off-materialized");
    assert!(row.len() > 1, "row must allow horizontal motion: {row:?}");

    app.type_char('l');
    assert_eq!(
        app.transcript_window().row_cursor.unwrap().byte_col,
        smelt_edit::text::next_grapheme_boundary(&row, start.byte_col)
    );

    app.type_char('h');
    assert_eq!(
        app.transcript_window().row_cursor.unwrap().byte_col,
        start.byte_col
    );
}

#[test]
fn transcript_line_end_uses_absolute_document_row() {
    let mut app = row_document_transcript_app(100, true);
    let materialized_head = transcript_buffer_lines(&app, 1).pop().unwrap_or_default();

    app.type_char('g');
    app.type_char('g');

    let start = app.transcript_window().row_cursor.unwrap();
    assert_eq!(start.row, 0);
    let row = app
        .transcript_rows_and_breaks_range(start.row, 1)
        .into_text_rows()
        .pop()
        .expect("absolute transcript row");
    assert_ne!(row, materialized_head, "row 0 must be off-materialized");
    assert!(!row.is_empty(), "row must have an end: {row:?}");

    app.type_char('$');

    assert_eq!(
        app.transcript_window().row_cursor.unwrap().byte_col,
        smelt_edit::text::prev_grapheme_boundary(&row, row.len())
    );
}

fn block_nav_app(vim: bool) -> TestApp {
    let mut app = TestApp::builder().with_vim(vim).build();
    app.set_terminal_size(80, 16);
    for turn in ["first", "second"] {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
            text: format!("{turn} question"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        for i in 0..30 {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("{turn} answer {i}").into(),
            });
        }
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

/// The first line of text at or below the cursor row: where the cursor's
/// block, or the blank padding that opens it, reads.
pub(super) fn transcript_cursor_line(app: &TestApp) -> String {
    let rows = app
        .transcript_window()
        .viewport
        .map_or(0, |viewport| viewport.rect.height);
    let row = app
        .transcript_cursor_screen_row(rows)
        .expect("cursor on screen");
    transcript_viewport_lines(app)
        .into_iter()
        .skip(usize::from(row))
        .map(|line| line.trim().to_string())
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Type `keys` into the transcript, one frame per key, and return the line
/// under the cursor.
fn block_nav(app: &mut TestApp, keys: &str) -> String {
    for key in keys.chars() {
        app.type_char(key);
        app.render_silent();
    }
    transcript_cursor_line(app)
}

#[test]
fn user_message_jumps_align_multiline_prompts_at_top() {
    for (vim, detail_lines) in [(false, 1), (true, 1), (false, 30), (true, 30)] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.set_terminal_size(80, 16);
        for turn in ["first", "second", "third"] {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
                text: format!(
                    "{turn} question\n{}{turn} final line",
                    format!("{turn} details\n").repeat(detail_lines)
                ),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            });
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: (0..30)
                    .map(|i| format!("{turn} answer {i}\n"))
                    .collect::<String>()
                    .into(),
            });
        }
        app.render_silent();
        app.focus_transcript();
        app.configure_transcript_vim(vim, VimMode::Normal);
        app.render_silent();
        for (forward, expected) in [
            (false, "third"),
            (false, "second"),
            (true, "third"),
            (false, "second"),
            (false, "first"),
        ] {
            if vim {
                block_nav(&mut app, if forward { "]u" } else { "[u" });
            } else {
                app.press_mod(
                    if forward { KeyCode::Down } else { KeyCode::Up },
                    KeyModifiers::ALT | KeyModifiers::SHIFT,
                );
                app.render_silent();
            }
            // The block opens below the scroll pill's row with a padding row;
            // the first one sits at the transcript top, where no pill shows.
            let rows = app.transcript_window().viewport.unwrap().rect.height;
            let text_row = if expected == "first" { 1 } else { 2 };
            assert_eq!(
                app.transcript_cursor_screen_row(rows),
                Some(text_row),
                "vim={vim}, forward={forward}"
            );
            let lines = transcript_viewport_lines(&app).join("\n");
            assert!(lines.contains(&format!("{expected} question")), "{lines}");
            assert!(lines.contains(&format!("{expected} details")), "{lines}");
            if detail_lines == 1 {
                assert!(lines.contains(&format!("{expected} final line")), "{lines}");
                assert!(lines.contains(&format!("{expected} answer 0")), "{lines}");
            } else {
                assert!(
                    !lines.contains(&format!("{expected} final line")),
                    "{lines}"
                );
            }
        }
    }
}

#[test]
fn user_message_jump_at_tail_keeps_the_full_prompt_visible() {
    let mut app = block_nav_app(true);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "final question\nfinal details\nfinal line".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.render_silent();
    assert_eq!(block_nav(&mut app, "gg]u]u"), "final question");
    let lines = transcript_viewport_lines(&app).join("\n");
    for expected in ["final question", "final details", "final line"] {
        assert!(lines.contains(expected), "{lines}");
    }
}

fn press_and_render(app: &mut TestApp, code: KeyCode, mods: KeyModifiers) -> String {
    app.press_mod(code, mods);
    app.render_silent();
    transcript_cursor_line(app)
}

fn ctrl_o(app: &mut TestApp) -> String {
    press_and_render(app, KeyCode::Char('o'), KeyModifiers::CONTROL)
}

fn ctrl_i(app: &mut TestApp) -> String {
    press_and_render(app, KeyCode::Tab, KeyModifiers::NONE)
}

/// The text of the cursor row and the ones around it.
fn text_at_cursor(app: &mut TestApp) -> Vec<String> {
    let row = transcript_row_cursor_row(app);
    let rows = app.transcript_rows_and_breaks_range(row.saturating_sub(2), 5);
    rows.rows.into_iter().map(|row| row.text).collect()
}

/// A vim transcript parked on its first row, and the text at the cursor where it
/// started, the first jump-list entry.
fn jump_app() -> (TestApp, Vec<String>) {
    let mut app = block_nav_app(true);
    let start = text_at_cursor(&mut app);
    block_nav(&mut app, "gg");
    (app, start)
}

#[test]
fn jump_list_returns_after_buffer_jumps() {
    let (mut app, _) = jump_app();
    block_nav(&mut app, "G");
    assert_eq!(ctrl_o(&mut app), "first question");
    assert_eq!(ctrl_i(&mut app), "second answer 29");
    assert_eq!(block_nav(&mut app, "gg"), "first question");
    assert_eq!(ctrl_o(&mut app), "second answer 29");
}

#[test]
fn jump_list_walks_block_motions_one_by_one() {
    let (mut app, start) = jump_app();
    block_nav(&mut app, "]u");
    block_nav(&mut app, "G");
    block_nav(&mut app, "[u");
    assert_eq!(ctrl_o(&mut app), "second answer 29");
    assert_eq!(ctrl_o(&mut app), "first question");
    ctrl_o(&mut app);
    assert_eq!(text_at_cursor(&mut app), start);
    ctrl_o(&mut app);
    assert_eq!(text_at_cursor(&mut app), start);
    assert_eq!(ctrl_i(&mut app), "first question");
}

#[test]
fn jump_list_ignores_plain_motions() {
    let (mut app, start) = jump_app();
    block_nav(&mut app, "jjjjjjj");
    ctrl_o(&mut app);
    assert_eq!(text_at_cursor(&mut app), start);
}

#[test]
fn jump_list_takes_counts_with_ctrl_o() {
    let (mut app, _) = jump_app();
    block_nav(&mut app, "]u");
    block_nav(&mut app, "G");
    block_nav(&mut app, "2");
    assert_eq!(ctrl_o(&mut app), "first question");
}

#[test]
fn jump_list_returns_from_searches() {
    let mut app = row_document_transcript_app(20, true);
    app.type_text("gg");
    app.type_char('/');
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    app.render_silent();
    let mut matches = vec![transcript_row_cursor_row(&app)];
    for _ in 0..2 {
        app.type_char('n');
        app.render_silent();
        matches.push(transcript_row_cursor_row(&app));
    }
    assert!(matches[0] < matches[1] && matches[1] < matches[2]);

    ctrl_o(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), matches[1]);
    ctrl_o(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), matches[0]);
}

fn lua_jump(app: &mut TestApp, opts: &str) -> bool {
    let moved = app
        .eval_lua::<bool>(&format!("return smelt.transcript.win:jump({opts})"))
        .expect("win:jump");
    app.render_silent();
    moved
}

#[test]
fn lua_walks_the_jump_list() {
    let (mut app, _) = jump_app();
    block_nav(&mut app, "G");
    let end = transcript_row_cursor_row(&app);
    assert!(lua_jump(&mut app, "{ older = 1 }"));
    assert_eq!(transcript_row_cursor_row(&app), 0);
    assert!(lua_jump(&mut app, "{ newer = 1 }"));
    assert_eq!(transcript_row_cursor_row(&app), end);
    assert!(!lua_jump(&mut app, "{ newer = 1 }"));
    assert!(lua_jump(&mut app, "{ older = 1 }"));
    assert!(lua_jump(&mut app, "{ previous = true }"));
    assert_eq!(transcript_row_cursor_row(&app), end);
}

#[test]
fn lua_reveal_leaves_a_jump_only_when_asked() {
    let (mut app, _) = jump_app();
    app.run_lua("smelt.transcript.win:reveal(21)");
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), 20);
    app.run_lua("smelt.transcript.win:reveal(41, { jump = true })");
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), 40);
    assert!(lua_jump(&mut app, "{ older = 1 }"));
    assert_eq!(transcript_row_cursor_row(&app), 20);
}

#[test]
fn lua_jump_rejects_ambiguous_options() {
    let (mut app, _) = jump_app();
    for opts in [
        "{}",
        "{ older = 1, newer = 1 }",
        "{ older = 1, previous = true }",
    ] {
        let result = app.eval_lua::<bool>(&format!(
            "return pcall(smelt.transcript.win.jump, smelt.transcript.win, {opts})"
        ));
        assert_eq!(result, Ok(false), "{opts}");
    }
}

#[test]
fn quote_quote_toggles_between_the_last_two_positions() {
    let (mut app, _) = jump_app();
    block_nav(&mut app, "G");
    assert_eq!(block_nav(&mut app, "''"), "first question");
    assert_eq!(block_nav(&mut app, "''"), "second answer 29");
    assert_eq!(block_nav(&mut app, "``"), "first question");
}

#[test]
fn block_motions_take_counts() {
    let mut app = block_nav_app(true);
    block_nav(&mut app, "G");
    assert_eq!(block_nav(&mut app, "2[u"), "first question");
    assert_eq!(block_nav(&mut app, "3]]"), "first answer 2");
}

#[test]
fn block_motions_step_over_every_block() {
    let mut app = block_nav_app(true);
    for (keys, expected) in [
        ("gg]]", "first answer 0"),
        ("]]", "first answer 1"),
        ("[[", "first answer 0"),
        ("[[", "first question"),
        ("]a", "first answer 0"),
        ("]a", "first answer 1"),
        ("[a", "first answer 0"),
    ] {
        assert_eq!(block_nav(&mut app, keys), expected);
        let rows = app.transcript_window().viewport.unwrap().rect.height;
        assert_eq!(app.transcript_cursor_screen_row(rows), Some(1), "{keys}");
    }
}

#[test]
fn block_motions_stay_put_past_the_last_block() {
    let mut app = block_nav_app(true);
    block_nav(&mut app, "G[u");
    let last = app.transcript_window().row_cursor;
    assert_eq!(block_nav(&mut app, "]u"), "second question");
    assert_eq!(app.transcript_window().row_cursor, last);
    block_nav(&mut app, "[u");
    let first = app.transcript_window().row_cursor;
    assert_eq!(block_nav(&mut app, "[u"), "first question");
    assert_eq!(app.transcript_window().row_cursor, first);
}

#[test]
fn block_motions_ignore_unbound_kinds() {
    let mut app = block_nav_app(true);
    block_nav(&mut app, "G");
    let before = transcript_cursor_line(&app);
    assert_eq!(block_nav(&mut app, "[x"), before);
}

#[test]
fn block_motions_compose_with_yank() {
    let mut app = block_nav_app(true);
    block_nav(&mut app, "ggy]u");
    let copied = app.tui.clipboard.kill_ring.current().text().to_string();
    assert!(copied.contains("first question"), "{copied:?}");
    assert!(!copied.contains("second question"), "{copied:?}");
}

#[test]
fn block_motions_extend_visual_selections() {
    let mut app = block_nav_app(true);
    block_nav(&mut app, "ggv");
    assert_eq!(block_nav(&mut app, "]u"), "second question");
    assert_eq!(app.transcript_window().vim_mode, VimMode::Visual);
}

#[test]
fn block_alt_arrows_work_without_vim() {
    let mut app = block_nav_app(false);
    app.configure_transcript_vim(false, VimMode::Normal);
    app.press_mod(KeyCode::Char('>'), KeyModifiers::ALT);
    app.render_silent();
    for expected in ["second question", "first question"] {
        app.press_mod(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT);
        app.render_silent();
        assert_eq!(transcript_cursor_line(&app), expected);
    }
    app.press_mod(KeyCode::Down, KeyModifiers::ALT);
    app.render_silent();
    assert_eq!(transcript_cursor_line(&app), "first answer 0");
}

#[test]
fn previous_user_message_key_enters_the_transcript_from_the_prompt() {
    let mut app = block_nav_app(false);
    app.configure_transcript_vim(false, VimMode::Normal);
    app.run_lua("smelt.prompt.win:focus()");
    app.type_text("draft");
    for expected in ["second question", "first question"] {
        app.press_mod(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT);
        app.render_silent();
        assert_eq!(transcript_cursor_line(&app), expected);
    }
    assert_eq!(app.prompt_source(), "draft");
}

#[test]
fn jump_keys_work_without_vim() {
    let mut app = block_nav_app(false);
    app.configure_transcript_vim(false, VimMode::Normal);
    app.press_mod(KeyCode::Char('>'), KeyModifiers::ALT);
    app.render_silent();
    let start = text_at_cursor(&mut app);
    app.press_mod(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT);
    app.render_silent();
    let moved = text_at_cursor(&mut app);
    assert_ne!(moved, start);

    ctrl_o(&mut app);
    assert_eq!(text_at_cursor(&mut app), start);
    ctrl_i(&mut app);
    assert_eq!(text_at_cursor(&mut app), moved);
}

#[test]
fn jump_keys_leave_the_prompt_alone() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("a");
    app.press(KeyCode::Tab);
    app.press_mod(KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert_eq!(app.prompt_source(), "a");
}

#[test]
fn block_chords_fall_through_when_the_prompt_is_focused() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.type_text("a[[b");
    assert_eq!(app.prompt_source(), "a[[b");
}

#[test]
fn block_motions_land_on_user_records() {
    let mut app = long_transcript_app(340, 78, 18);
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    block_nav(&mut app, "G");

    let mut expected = previous_user_before(340);
    for _ in 0..6 {
        let line = block_nav(&mut app, "[u");
        assert!(
            line.contains(&format!("record-{expected:04}")),
            "expected user record {expected}, cursor line {line:?}, viewport {:?}",
            transcript_viewport_lines(&app)
        );
        expected = previous_user_before(expected);
    }
}

#[test]
fn user_message_jump_lands_on_the_text_below_the_pill_row() {
    for sent_at_ms in [None, Some(1_700_000_000_000)] {
        let mut app = TestApp::builder().with_vim(true).build();
        app.set_terminal_size(80, 16);
        for turn in ["first", "second", "third"] {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
                text: format!("{turn} question"),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms,
            });
            for i in 0..30 {
                app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                    content: format!("{turn} answer {i}").into(),
                });
            }
        }
        app.render_silent();
        app.focus_transcript();
        app.configure_transcript_vim(true, VimMode::Normal);
        app.render_silent();
        block_nav(&mut app, "G");
        // The pill covers row 0 and names the previous message; the block's
        // timestamp or padding row follows, then its text. The first message
        // sits at the transcript top, where no pill shows.
        for (expected, pill, text_row) in [
            ("third", Some("second question"), 2),
            ("second", Some("first question"), 2),
            ("first", None, 1),
        ] {
            assert_eq!(block_nav(&mut app, "[u"), format!("{expected} question"));
            let rows = app.transcript_window().viewport.unwrap().rect.height;
            let context = format!("{expected}, sent_at_ms={sent_at_ms:?}");
            assert_eq!(
                app.transcript_cursor_screen_row(rows),
                Some(text_row),
                "{context}"
            );
            assert_eq!(
                app.transcript_window().row_cursor.unwrap().byte_col,
                1,
                "the cursor sits on the text column: {context}"
            );
            let pill_open = app
                .ui_probe()
                .named_win("smelt.scroll_pills.top.win")
                .is_some();
            let label = app
                .ui_probe()
                .named_buf("smelt.scroll_pills.top.buf")
                .filter(|_| pill_open)
                .and_then(|buf| app.ui_probe().buf(buf))
                .and_then(|buf| buf.get_line(0).map(top_scroll_pill_text));
            assert_eq!(label.as_deref(), pill, "{context}");
        }
    }
}

/// A chat of `turns` timestamped turns whose user messages cycle through a
/// short line, three lines, a message taller than the viewport and a wrapped
/// paragraph. Every answer spans several rows and every third turn runs a tool.
fn varied_chat_blocks(turns: usize) -> Vec<smelt_transcript::transcript_model::Block> {
    use smelt_transcript::transcript_model::Block;
    let mut blocks = Vec::new();
    for t in 0..turns {
        let text = match t % 4 {
            0 => format!("u{t:03} short question"),
            1 => format!("u{t:03} first line\nsecond line\nthird line"),
            2 => format!(
                "u{t:03} tall {}",
                (0..30)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            _ => format!("u{t:03} wrapped {}", "word ".repeat(40)),
        };
        blocks.push(Block::User {
            text,
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: Some(1_700_000_000_000 + t as u64 * 60_000),
        });
        blocks.push(Block::Text {
            content: format!("a{t:03} answer\n\n{}", "para ".repeat(30 + (t % 3) * 40)).into(),
        });
        if t % 3 == 0 {
            blocks.push(Block::ToolCall {
                call_id: format!("grep-{t}"),
                name: "grep".into(),
                summary: protocol::StyledLines::from_plain(format!("t{t:03} grep needle")),
                args: std::collections::HashMap::from([(
                    "pattern".to_string(),
                    serde_json::json!("needle"),
                )])
                .into(),
            });
        }
    }
    blocks
}

fn varied_chat_app(turns: usize) -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 20);
    for block in varied_chat_blocks(turns) {
        app.push_transcript_block(block);
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

fn resumed_varied_chat_app(turns: usize) -> TestApp {
    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for block in varied_chat_blocks(turns) {
        source.push(block);
    }
    let mut app = transcript_app_of(source.history.block_records(), 80, 20);
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

/// The block laid out at transcript row `row`.
fn transcript_block_at_row(
    app: &mut TestApp,
    row: RowIndex,
) -> Option<smelt_transcript::transcript_model::BlockId> {
    let width = app.tui.transcript_width() as u16;
    match app
        .tui
        .transcript
        .viewport_anchor_at_row(&app.tui.lua, width, row)
    {
        TranscriptViewportAnchor::Content { block_id, .. } => Some(block_id),
        _ => None,
    }
}

/// The cursor, its viewport row, and the viewport line it sits on.
fn transcript_cursor_at(app: &TestApp) -> (smelt_edit::DocPosition, Option<u16>, String) {
    let rows = app.transcript_window().viewport.unwrap().rect.height;
    let cursor = app.transcript_window().row_cursor.unwrap();
    let screen = app.transcript_cursor_screen_row(rows);
    let line = screen
        .and_then(|row| transcript_viewport_lines(app).get(row as usize).cloned())
        .unwrap_or_default();
    (cursor, screen, line)
}

fn top_pill_label(app: &TestApp) -> Option<String> {
    app.ui_probe().named_win("smelt.scroll_pills.top.win")?;
    let buf = app.ui_probe().named_buf("smelt.scroll_pills.top.buf")?;
    Some(top_scroll_pill_text(app.ui_probe().buf(buf)?.get_line(0)?))
}

/// Walks every user message with `keys` from the end the walk starts at and
/// checks each lands on the message text, just below the pill naming the
/// message before it, until the walk stops at the last message.
fn assert_user_message_walk(app: &mut TestApp, keys: &str, order: &[usize], context: &str) {
    for (step, &turn) in order.iter().enumerate() {
        block_nav(app, keys);
        let (cursor, screen, line) = transcript_cursor_at(app);
        let context = format!("{context} {keys} step {step}");
        assert!(
            line.starts_with(&format!(" u{turn:03} ")),
            "{context}: cursor line {line:?}"
        );
        assert_eq!(cursor.byte_col, 1, "{context}: the cursor is on the text");
        let pill = (turn > 0).then(|| format!("u{:03}", turn - 1));
        let label = top_pill_label(app);
        assert_eq!(
            label.as_deref().map(|label| &label[..4]),
            pill.as_deref(),
            "{context}: pill"
        );
        let at_bottom = {
            let window = app.transcript_window();
            let viewport = window.viewport.unwrap();
            window.scroll_top + RowIndex::from(viewport.rect.height) >= viewport.total_rows
        };
        if turn == 0 {
            assert_eq!(screen, Some(1), "{context}: the first message has no pill");
        } else if !at_bottom {
            assert_eq!(screen, Some(2), "{context}: the block sits below the pill");
        }
    }
    let before = app.transcript_window().row_cursor;
    let scroll_before = app.transcript_window().scroll_top;
    block_nav(app, keys);
    assert_eq!(
        app.transcript_window().row_cursor,
        before,
        "{context} {keys}: no message lies that way, so the cursor stays put"
    );
    assert_eq!(
        app.transcript_window().scroll_top,
        scroll_before,
        "{context}"
    );
}

#[test]
fn user_message_jumps_land_on_every_message_text_below_the_pill() {
    let mut app = varied_chat_app(12);
    block_nav(&mut app, "G");
    let backward = (0..12).rev().collect::<Vec<_>>();
    assert_user_message_walk(&mut app, "[u", &backward, "live");
    let forward = (1..12).collect::<Vec<_>>();
    assert_user_message_walk(&mut app, "]u", &forward, "live");
}

#[test]
fn resumed_user_message_jumps_land_on_every_message_text_below_the_pill() {
    let mut app = resumed_varied_chat_app(40);
    block_nav(&mut app, "G");
    let backward = (0..40).rev().collect::<Vec<_>>();
    assert_user_message_walk(&mut app, "[u", &backward, "resumed");
    let forward = (1..40).collect::<Vec<_>>();
    assert_user_message_walk(&mut app, "]u", &forward, "resumed");
}

/// A session resumed from the store with `turns` user turns, each followed
/// by an answer tall enough that only the newest turns load with the tail.
/// Every display row of turn `t` names it: `u{t:03}` or `a{t:03}`. Prompts
/// carry a send time, so each opens with a header row above its text.
fn saved_tall_chat_app(turns: usize) -> TestApp {
    use smelt_transcript::transcript_model::Block;
    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for t in 0..turns {
        source.push(Block::User {
            text: format!("u{t:03} question"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: Some(1_792_088_518_793),
        });
        source.push(Block::Text {
            content: (0..30)
                .map(|_| format!("{}\n", format!("a{t:03} ").repeat(40)))
                .collect::<String>()
                .into(),
        });
    }
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 20);
    app.resume_saved(&source.history.block_records());
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

#[test]
fn user_message_jumps_typed_at_once_each_move_one_message_back() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    let mut expected = TURNS;
    while expected > 3 {
        app.type_at_once("[u[u[u");
        expected -= 3;
        app.render_silent();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "three presses should land on u{expected:03}, cursor line {line:?}"
        );
    }
}

/// The turn the transcript cursor is on, from the marker its row shows. A
/// blank row belongs to the nearest turn above it, or below it at the top.
fn cursor_turn(app: &TestApp) -> usize {
    let rows = app
        .transcript_window()
        .viewport
        .map_or(0, |viewport| viewport.rect.height);
    let row = usize::from(
        app.transcript_cursor_screen_row(rows)
            .expect("cursor on screen"),
    );
    let lines = transcript_viewport_lines(app);
    let turn = |line: &String| {
        line.split_whitespace().find_map(|word| {
            let digits = word.strip_prefix(['u', 'a'])?;
            (digits.len() == 3).then(|| digits.parse().ok())?
        })
    };
    lines[..=row]
        .iter()
        .rev()
        .find_map(turn)
        .or_else(|| lines[row..].iter().find_map(turn))
        .unwrap_or_else(|| panic!("no turn marker near cursor row {row}: {lines:#?}"))
}

#[test]
fn counted_user_message_jumps_reach_earlier_entries() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    for (keys, expected) in [("50[u", 250), ("100[u", 150), ("120]u", 270), ("3[u", 267)] {
        app.type_at_once(keys);
        app.render_silent();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "{keys} should land on u{expected:03}, cursor line {line:?}"
        );
    }
}

#[test]
fn edge_motions_typed_at_once_land_on_the_last_one() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    for (keys, expected) in [
        ("ggG", TURNS - 1),
        ("Ggg", 0),
        ("gg50[uG", TURNS - 1),
        ("G]ugg", 0),
        ("gg]u", 1),
        ("gg]u]u", 2),
        ("G[u[u", TURNS - 2),
    ] {
        block_nav(&mut app, "G");
        app.type_at_once(keys);
        app.render_silent();
        assert_eq!(cursor_turn(&app), expected, "{keys}");
        let screen = app.presented_frame().rows;
        let near_head = expected < 3;
        assert!(
            near_head || !screen.iter().any(|row| row.contains("u000")),
            "{keys} drew the first turn at the tail: {screen:#?}"
        );
    }
}

#[test]
fn long_upward_motions_never_move_the_cursor_back_down() {
    const TURNS: usize = 300;
    fn press_at_once(app: &mut TestApp, key: char, times: usize) {
        let press = key_press(KeyCode::Char(key), KeyModifiers::CONTROL);
        app.feed_batch(std::iter::repeat_n(press, times));
    }
    // Each batch moves further than one turn, about 95 rows.
    type Motion = (&'static str, fn(&mut TestApp));
    let motions: [Motion; 3] = [
        ("300k", |app| app.type_at_once("300k")),
        ("12 Ctrl-U", |app| press_at_once(app, 'u', 12)),
        ("6 Ctrl-B", |app| press_at_once(app, 'b', 6)),
    ];
    let mut app = saved_tall_chat_app(TURNS);
    for (name, motion) in motions {
        block_nav(&mut app, "G");
        let mut turn = cursor_turn(&app);
        while turn > 0 {
            motion(&mut app);
            motion(&mut app);
            app.render_silent();
            let next = cursor_turn(&app);
            assert!(next < turn, "{name} moved from turn {turn} to {next}");
            app.render_silent();
            assert_eq!(cursor_turn(&app), next, "{name} drifted after it settled");
            turn = next;
        }
    }
}

/// A saved chat of `turns` turns whose first ones show, reached with `gg`,
/// while the UI has none of the latest.
fn chat_at_its_start(turns: usize) -> TestApp {
    let mut app = saved_tall_chat_app(turns);
    block_nav(&mut app, "gg");
    assert_eq!(cursor_turn(&app), 0);
    assert!(app.tui.transcript.lacks_end());
    app
}

fn turns_on_screen(app: &TestApp) -> Vec<usize> {
    let mut turns = transcript_viewport_lines(app)
        .iter()
        .flat_map(|line| line.split_whitespace())
        .filter_map(|word| word.strip_prefix(['u', 'a']))
        .filter(|digits| digits.len() == 3)
        .filter_map(|digits| digits.parse().ok())
        .collect::<Vec<_>>();
    turns.dedup();
    turns
}

#[test]
fn ends_of_a_long_transcript_show_without_the_entries_between() {
    const TURNS: usize = 300;
    let mut app = chat_at_its_start(TURNS);
    let known = app.tui.transcript.history().record_count();
    assert!(known < TURNS, "`gg` got {known} records");
    let view = app.tui.transcript.committed_view().expect("a view");
    assert!(view.state.at_top && !view.state.at_bottom && !view.state.following_tail);

    block_nav(&mut app, "G");
    assert_eq!(cursor_turn(&app), TURNS - 1);
    assert!(!app.tui.transcript.lacks_end());
    assert!(app.transcript_window().is_following_tail());
    assert!(app.tui.transcript.history().record_count() < TURNS);
}

#[test]
fn scrolling_down_from_the_start_reaches_every_turn_and_then_the_tail() {
    const TURNS: usize = 90;
    let mut app = chat_at_its_start(TURNS);
    let mut seen = 0;
    for _ in 0..2_000 {
        if app.transcript_window().is_following_tail() {
            break;
        }
        press_and_render(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        for turn in turns_on_screen(&app) {
            assert!(
                turn == seen || turn == seen + 1,
                "turn {turn} came after turn {seen}"
            );
            seen = turn;
        }
    }
    assert_eq!(seen, TURNS - 1);
    assert!(app.transcript_window().is_following_tail());
}

#[test]
fn a_ui_that_goes_through_a_long_transcript_keeps_only_a_part_of_it() {
    const TURNS: usize = 350;
    let mut app = chat_at_its_start(TURNS);
    let held = |app: &TestApp| app.tui.transcript.history().resident_retained_bytes();
    let mut most = 0;
    for (key, turns) in [
        ('f', &mut (0..TURNS) as &mut dyn Iterator<Item = usize>),
        ('b', &mut (0..TURNS).rev()),
    ] {
        let mut seen = turns.next().unwrap();
        let mut next = turns.next();
        for _ in 0..8_000 {
            if next.is_none() {
                break;
            }
            press_and_render(&mut app, KeyCode::Char(key), KeyModifiers::CONTROL);
            most = most.max(held(&app));
            let mut shown = turns_on_screen(&app);
            if key == 'b' {
                shown.reverse();
            }
            for turn in shown {
                if Some(turn) == next {
                    (seen, next) = (turn, turns.next());
                }
                assert_eq!(turn, seen, "Ctrl-{key} passed over a turn");
            }
        }
        assert_eq!(next, None, "Ctrl-{key} stopped after turn {seen}");
    }
    assert!(most < 2 * 1024 * 1024, "held {most} bytes");
    assert!(app.tui.transcript.history().record_count() < TURNS);
}

#[test]
fn a_ui_that_follows_a_growing_transcript_keeps_only_its_end() {
    let mut app = saved_tall_chat_app(3);
    block_nav(&mut app, "gg");
    app.tui.scroll_window(
        crate::app::TRANSCRIPT_WIN,
        crate::app::transcript_scroll::WindowScrollCommand::Tail,
    );
    app.render_silent();
    let (count, mut most) = (300, 0);
    for index in 0..count {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("answer {index} {}", "word ".repeat(2_000)).into(),
        });
        app.sync();
        app.render_silent();
        most = most.max(app.tui.transcript.history().resident_retained_bytes());
    }
    assert!(most < 2 * 1024 * 1024, "held {most} bytes");
    assert!(app.transcript_window().is_following_tail());
    let latest = app.tui.transcript.history().blocks().last().copied();
    let latest = latest.and_then(|id| app.tui.transcript.history().first_line(id));
    assert!(latest.is_some_and(|line| line.starts_with(&format!("answer {}", count - 1))));

    block_nav(&mut app, "gg");
    assert_eq!(cursor_turn(&app), 0);
}

#[test]
fn a_ui_that_follows_the_tail_keeps_it_when_much_arrives_between_two_frames() {
    let mut app = saved_tall_chat_app(3);
    app.render_silent();
    assert!(app.transcript_window().is_following_tail());
    for index in 0..300 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("answer {index} {}", "word ".repeat(2_000)).into(),
        });
        app.sync();
    }
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "the newest answer".into(),
    });
    app.sync();
    app.render_silent();
    assert!(app.transcript_window().is_following_tail());
    let screen = transcript_viewport_lines(&app);
    assert!(
        screen.iter().any(|line| line.contains("the newest answer")),
        "{screen:#?}"
    );
}

#[test]
fn bottom_of_the_known_entries_is_not_the_tail() {
    let mut app = chat_at_its_start(300);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "the newest answer".into(),
    });
    app.render_silent();
    assert_eq!(turns_on_screen(&app), [0]);

    app.tui.scroll_window(
        crate::app::TRANSCRIPT_WIN,
        crate::app::transcript_scroll::WindowScrollCommand::Tail,
    );
    assert!(!app.transcript_window().is_following_tail());
    app.sync();
    app.render_silent();
    assert!(app.transcript_window().is_following_tail());
    let screen = transcript_viewport_lines(&app);
    assert!(
        screen.iter().any(|line| line.contains("the newest answer")),
        "{screen:#?}"
    );
}

#[test]
fn entries_of_a_jump_that_was_given_up_do_not_move_the_view() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    let start = smelt_edit::DocumentCommand::moving(smelt_edit::Motion::BufferStart);
    let window = crate::app::TRANSCRIPT_WIN;
    assert!(app.tui.command_waits(window, start, None));
    app.tui.transcript.seek.give_up_in(window);
    app.sync();
    app.render_silent();
    assert_eq!(turns_on_screen(&app), [TURNS - 1]);
    assert!(app.transcript_window().is_following_tail());
}

#[test]
fn jump_list_and_marks_return_to_entries_that_left() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    block_nav(&mut app, "2[uma");
    let marked = transcript_cursor_line(&app);
    assert!(marked.starts_with("u298 "), "{marked}");
    for back in ["''", "'a"] {
        block_nav(&mut app, "gg");
        assert_eq!(cursor_turn(&app), 0);
        assert_eq!(block_nav(&mut app, back), marked, "{back}");
    }
    ctrl_o(&mut app);
    assert_eq!(cursor_turn(&app), 0);
    assert_eq!(ctrl_i(&mut app), marked);
}

#[test]
fn counted_rows_and_parts_count_from_the_start_of_the_transcript() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    block_nav(&mut app, "gg");
    app.type_text("39j");
    app.render_silent();
    let row_40 = text_at_cursor(&mut app);
    for keys in ["40G", "40gg"] {
        block_nav(&mut app, "G");
        block_nav(&mut app, keys);
        assert_eq!(text_at_cursor(&mut app), row_40, "{keys}");
    }

    let mut whole = saved_tall_chat_app(TURNS);
    whole.fetch_whole_transcript();
    for app in [&mut whole, &mut app] {
        app.type_text("G5000G");
        app.render_silent();
    }
    // Rows that were never laid out are estimates.
    assert!(cursor_turn(&app).abs_diff(cursor_turn(&whole)) <= TURNS / 10);

    block_nav(&mut app, "G");
    block_nav(&mut app, "50%");
    assert_eq!(cursor_turn(&app), TURNS / 2);
    assert!(app.tui.transcript.history().record_count() < TURNS);
}

#[test]
fn search_finds_matches_on_both_sides_of_the_known_entries() {
    const TURNS: usize = 120;
    let mut app = chat_at_its_start(TURNS);
    let find = |app: &mut TestApp, keys: &str| {
        app.type_text(keys);
        app.press(KeyCode::Enter);
        app.render_silent();
        cursor_turn(app)
    };
    assert_eq!(find(&mut app, "/u090"), 90);
    assert!(app.tui.transcript.lacks_end());
    assert_eq!(find(&mut app, "/u005"), 5, "around the end");

    let mut app = chat_at_its_start(TURNS);
    assert_eq!(find(&mut app, "?u100"), 100, "around the start");

    let mut app = saved_tall_chat_app(TURNS);
    app.type_text("50%");
    app.render_silent();
    assert!(app.tui.lacks_transcript_start());
    assert_eq!(find(&mut app, "?u003"), 3);
}

#[test]
fn selections_and_yanks_keep_every_entry_that_they_span() {
    const TURNS: usize = 120;
    let every_turn = |app: &TestApp, keys: &str| {
        let text = app.tui.clipboard.kill_ring.current().text().to_owned();
        for turn in 0..TURNS {
            let question = format!("u{turn:03} question");
            assert!(text.contains(&question), "{keys} lacks {question}");
        }
    };
    for keys in ["Gygg", "GVggy"] {
        let mut app = saved_tall_chat_app(TURNS);
        block_nav(&mut app, keys);
        every_turn(&app, keys);
    }
    for keys in ["yG", "VGy"] {
        let mut app = chat_at_its_start(TURNS);
        block_nav(&mut app, keys);
        every_turn(&app, keys);
    }
}

#[test]
fn the_view_stays_where_the_user_reads_when_the_session_starts_over() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    let start_over = |app: &mut TestApp| {
        app.tui.viewer().expect("a session").start_over();
        app.sync();
        app.render_silent();
        app.sync();
        app.render_silent();
    };
    block_nav(&mut app, "50%");
    block_nav(&mut app, "7jzz3k");
    let shown = transcript_viewport_lines(&app);
    let cursor = text_at_cursor(&mut app);
    assert_ne!(turns_on_screen(&app), [TURNS - 1]);
    start_over(&mut app);
    assert_eq!(transcript_viewport_lines(&app), shown);
    assert_eq!(text_at_cursor(&mut app), cursor);

    block_nav(&mut app, "G");
    start_over(&mut app);
    assert_eq!(turns_on_screen(&app), [TURNS - 1]);
    assert!(app.transcript_window().is_following_tail());
}

#[test]
fn entries_of_a_selection_leave_once_it_ends() {
    let mut app = saved_tall_chat_app(300);
    let held = |app: &TestApp| app.tui.transcript.history().resident_retained_bytes();
    let answer = |app: &mut TestApp| {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: "short".into(),
        });
        app.sync();
        app.render_silent();
    };
    block_nav(&mut app, "GVgg");
    answer(&mut app);
    answer(&mut app);
    let selected = held(&app);
    assert!(selected > 2 * 1024 * 1024, "held {selected} bytes");

    app.press(KeyCode::Esc);
    app.render_silent();
    answer(&mut app);
    let left = held(&app);
    assert!(left < 2 * 1024 * 1024, "held {left} bytes");
}

#[test]
fn scrollbar_goes_to_any_part_of_a_long_transcript() {
    const TURNS: usize = 300;
    let mut app = saved_tall_chat_app(TURNS);
    let viewport = app.transcript_window().viewport.expect("a viewport");
    let last = viewport.rect.height - 1;
    for (row, expected) in [(0, 0), (last / 2, TURNS / 2), (last, TURNS - 1), (0, 0)] {
        app.transcript_scroll_probe_scrollbar_click(row);
        app.sync();
        app.render_silent();
        let turns = turns_on_screen(&app);
        assert!(
            turns
                .iter()
                .any(|turn| turn.abs_diff(expected) <= TURNS / 10),
            "row {row} shows {turns:?}, not {expected}"
        );
        assert!(app.tui.transcript.history().record_count() < TURNS);
    }
    assert_eq!(turns_on_screen(&app), [0]);
}

/// From each row of `rows`, every block motion either lands on the text start
/// of a block of its kind past the cursor, below the pill, or stays put
/// because no such block lies that way.
fn assert_block_jumps_from_rows(
    app: &mut TestApp,
    rows: impl Iterator<Item = RowIndex>,
    context: &str,
) {
    const MOTIONS: [(&str, &str); 8] = [
        ("[u", " u"),
        ("]u", " u"),
        ("[a", "a"),
        ("]a", "a"),
        ("[t", "* grep"),
        ("]t", "* grep"),
        ("[[", ""),
        ("]]", ""),
    ];
    // The first and last landing of each kind bound where it may stay put.
    let mut bounds = Vec::new();
    for (keys, _) in MOTIONS {
        let forward = keys.starts_with(']');
        let flipped = if forward {
            keys.replace(']', "[")
        } else {
            keys.replace('[', "]")
        };
        block_nav(app, if forward { "G" } else { "gg" });
        block_nav(app, &flipped);
        bounds.push(transcript_cursor_at(app).0);
    }
    for row in rows {
        for ((keys, prefix), bound) in MOTIONS.into_iter().zip(&bounds) {
            block_nav(app, "gg");
            if row > 0 {
                block_nav(app, &format!("{row}j"));
            }
            let (from, _, from_line) = transcript_cursor_at(app);
            block_nav(app, keys);
            let (to, screen, line) = transcript_cursor_at(app);
            let forward = keys.starts_with(']');
            let context = format!("{context}: {keys} from {from:?} {from_line:?}");
            if to == from {
                // A block's chrome rows above its text belong to it, so a
                // forward motion from the last one's chrome has nowhere to go.
                let at_edge = if forward {
                    from >= *bound
                        || transcript_block_at_row(app, from.row)
                            == transcript_block_at_row(app, bound.row)
                } else {
                    from <= *bound
                };
                assert!(at_edge, "{context}: stayed put with a block that way");
                continue;
            }
            assert!(
                if forward { to > from } else { to < from },
                "{context}: went {to:?}"
            );
            let text = &line[to.byte_col.min(line.len())..];
            assert!(
                text.starts_with(prefix.trim_start()) && !text.starts_with(' '),
                "{context}: landed on {line:?} at {}",
                to.byte_col
            );
            let window = app.transcript_window();
            let viewport = window.viewport.unwrap();
            let at_bottom =
                window.scroll_top + RowIndex::from(viewport.rect.height) >= viewport.total_rows;
            assert!(
                matches!(screen, Some(1 | 2)) || at_bottom,
                "{context}: landed on screen row {screen:?}"
            );
        }
    }
}

#[test]
fn block_jumps_from_any_row_land_on_a_block_text_start() {
    let mut app = varied_chat_app(6);
    let total = app.transcript_total_rows();
    assert_block_jumps_from_rows(&mut app, 0..total, "live");
}

#[test]
fn resumed_block_jumps_reveal_blocks_at_the_edge_of_the_known_run() {
    // The UI knows the latest entries of a resumed session. A jump past them
    // has to wait for more.
    let mut app = resumed_varied_chat_app(80);
    assert_block_jumps_from_rows(&mut app, (220..272).step_by(3), "resumed");
}
