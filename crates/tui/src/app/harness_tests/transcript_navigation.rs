use super::transcript_scroll::{
    previous_heterogeneous_user_before, resumed_heterogeneous_transcript_app,
    resumed_transcript_app_from_records,
};
use super::*;
use crate::app::transcript_scroll::TranscriptViewportAnchor;
use crate::smelt_edit::RowIndex;

fn first_transcript_action_position(
    app: &mut TestApp,
) -> (
    crate::smelt_edit::DocPosition,
    smelt_core::buffer::SpanAction,
) {
    let total_rows = app.transcript_total_rows();
    for row in 0..total_rows {
        let display_rows = app.transcript_rows_and_breaks_range(row, 1);
        let Some(display_row) = display_rows.rows.into_iter().next() else {
            continue;
        };
        let Some(action) = display_row.actions.into_iter().next() else {
            continue;
        };
        let byte_col = crate::smelt_edit::text::cell_to_byte(&display_row.text, action.cell_start);
        return (
            crate::smelt_edit::DocPosition { row, byte_col },
            action.action,
        );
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

fn transcript_text_position(app: &mut TestApp, needle: &str) -> crate::smelt_edit::DocPosition {
    for row in 0..app.transcript_total_rows() {
        let display_rows = app.transcript_rows_and_breaks_range(row, 1);
        let Some(display_row) = display_rows.rows.into_iter().next() else {
            continue;
        };
        if let Some(byte_col) = display_row.text.find(needle) {
            return crate::smelt_edit::DocPosition { row, byte_col };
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
        crate::smelt_edit::DocPosition {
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
        crate::smelt_edit::text::next_grapheme_boundary(&row, start.byte_col)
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
        crate::smelt_edit::text::prev_grapheme_boundary(&row, row.len())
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

/// A vim transcript parked on its first row, and the cursor row it started
/// from, the first jump-list entry.
fn jump_app() -> (TestApp, RowIndex) {
    let mut app = block_nav_app(true);
    let start = transcript_row_cursor_row(&app);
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
    assert_eq!(transcript_row_cursor_row(&app), start);
    ctrl_o(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), start);
    assert_eq!(ctrl_i(&mut app), "first question");
}

#[test]
fn jump_list_ignores_plain_motions() {
    let (mut app, start) = jump_app();
    block_nav(&mut app, "jjjjjjj");
    ctrl_o(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), start);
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
    let copied = app
        .core_probe()
        .clipboard
        .kill_ring
        .current()
        .text()
        .to_string();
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
    let start = transcript_row_cursor_row(&app);
    app.press_mod(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT);
    app.render_silent();
    let moved = transcript_row_cursor_row(&app);
    assert_ne!(moved, start);

    ctrl_o(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), start);
    ctrl_i(&mut app);
    assert_eq!(transcript_row_cursor_row(&app), moved);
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
fn resumed_sparse_block_motions_land_on_user_records() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(340, 78, 18);
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    block_nav(&mut app, "G");

    let mut expected = previous_heterogeneous_user_before(340);
    for _ in 0..6 {
        let reads_before = app
            .conversation_probe()
            .transcript()
            .extent_store_read_count_for_harness();
        let line = block_nav(&mut app, "[u");
        let reads = app
            .conversation_probe()
            .transcript()
            .extent_store_read_count_for_harness()
            - reads_before;
        assert!(
            reads <= 16,
            "block motion read {reads} extents from the store"
        );
        assert!(
            line.contains(&format!("record-{expected:04}")),
            "expected user record {expected}, cursor line {line:?}, viewport {:?}",
            transcript_viewport_lines(&app)
        );
        expected = previous_heterogeneous_user_before(expected);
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

fn resumed_varied_chat_app(turns: usize) -> (TestApp, tempfile::TempDir) {
    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for block in varied_chat_blocks(turns) {
        source.push(block);
    }
    let (mut app, dir) =
        resumed_transcript_app_from_records(source.history.block_records(), 80, 20);
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    (app, dir)
}

/// The block laid out at transcript row `row`.
fn transcript_block_at_row(
    app: &mut TestApp,
    row: RowIndex,
) -> Option<smelt_transcript::transcript_model::BlockId> {
    let width = app.tui.transcript_width() as u16;
    match app
        .tui
        .conversation
        .transcript_mut()
        .viewport_anchor_at_row(&app.tui.lua, width, row)
    {
        TranscriptViewportAnchor::Content { block_id, .. } => Some(block_id),
        _ => None,
    }
}

/// The cursor, its viewport row, and the viewport line it sits on.
fn transcript_cursor_at(app: &TestApp) -> (crate::smelt_edit::DocPosition, Option<u16>, String) {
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
    let (mut app, _dir) = resumed_varied_chat_app(40);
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
fn store_backed_tall_chat_app(turns: usize) -> TestApp {
    use smelt_transcript::transcript_model::Block;
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 20);
    let session_id = app.session_snapshot().id.clone();
    let mut session =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    session.id = session_id.clone();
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
    let records = source.history.block_records();
    session.history = (0..records.len())
        .map(|idx| protocol::HistoryItem::user(protocol::Content::text(format!("item {idx}"))))
        .collect();
    let sessions = app.core_probe().sessions.clone();
    sessions
        .store()
        .writer(&session_id)
        .unwrap()
        .commit(
            &smelt_session::store_identity(&session),
            &smelt_session::full_commit(&session).unwrap(),
        )
        .unwrap();
    let store_address = sessions.address(session_id.clone());
    crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records).unwrap();
    assert!(app.resume_session(&session_id));
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

#[test]
fn user_message_jumps_pressed_during_window_loads_each_move_one_message_back() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    let mut expected = TURNS;
    let mut waited_on_load = false;
    while expected > 3 {
        for _ in 0..3 {
            app.type_unsettled("[u");
            waited_on_load |= app.tui.conversation.transcript().window_load_is_pending();
        }
        expected -= 3;
        app.settle_window_loads();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "three presses should land on u{expected:03}, cursor line {line:?}"
        );
    }
    assert!(waited_on_load, "the walk never waited on a window load");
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
fn user_message_jumps_after_layout_invalidation_move_one_message_back() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    for expected in (TURNS - 12..TURNS).rev() {
        // A record-window switch between frames drops the exact layout the
        // cursor row was presented with.
        app.tui
            .conversation
            .transcript_mut()
            .invalidate_layout_for_test();
        app.type_text("[u");
        app.render_silent();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "the jump should land on u{expected:03}, cursor line {line:?}"
        );
    }
}

#[test]
fn user_message_jumps_forward_during_window_loads_each_move_one_message_on() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
    block_nav(&mut app, "gg");
    assert_eq!(cursor_turn(&app), 0);
    let mut expected = 0;
    let mut waited_on_load = false;
    while expected + 3 < TURNS {
        for _ in 0..3 {
            app.type_unsettled("]u");
            waited_on_load |= app.tui.conversation.transcript().window_load_is_pending();
        }
        expected += 3;
        app.settle_window_loads();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "three presses should land on u{expected:03}, cursor line {line:?}"
        );
    }
    assert!(waited_on_load, "the walk never waited on a window load");
}

#[test]
fn user_message_jumps_stay_exact_when_window_loads_land_between_presses() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    let mut expected = TURNS;
    for step in 0..120 {
        app.type_unsettled("[u");
        expected -= 1;
        if step % 3 != 0 {
            app.deliver_load_step();
        }
        if !app.tui.conversation.transcript().window_load_is_pending() {
            assert_eq!(
                cursor_turn(&app),
                expected,
                "press {step} landed off target"
            );
        }
    }
    app.settle_window_loads();
    assert_eq!(cursor_turn(&app), expected);
}

#[test]
fn counted_user_message_jumps_cross_unloaded_turns() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
    block_nav(&mut app, "G");
    for (keys, expected) in [("50[u", 250), ("100[u", 150), ("120]u", 270), ("3[u", 267)] {
        app.type_unsettled(keys);
        app.settle_window_loads();
        let line = transcript_cursor_line(&app);
        assert!(
            line.starts_with(&format!("u{expected:03} ")),
            "{keys} should land on u{expected:03}, cursor line {line:?}"
        );
    }
}

#[test]
fn edge_motions_pressed_during_window_loads_land_on_the_last_one() {
    const TURNS: usize = 300;
    let mut app = store_backed_tall_chat_app(TURNS);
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
        app.type_unsettled(keys);
        app.settle_window_loads();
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
fn long_upward_motions_during_window_loads_never_move_the_cursor_back_down() {
    const TURNS: usize = 300;
    fn press_unsettled(app: &mut TestApp, key: char, times: usize) {
        for _ in 0..times {
            app.press_mod(KeyCode::Char(key), KeyModifiers::CONTROL);
            app.render_unsettled_silent();
        }
    }
    // Each batch moves further than one turn, about 95 rows.
    type Motion = (&'static str, fn(&mut TestApp));
    let motions: [Motion; 3] = [
        ("300k", |app| app.type_unsettled("300k")),
        ("12 Ctrl-U", |app| press_unsettled(app, 'u', 12)),
        ("6 Ctrl-B", |app| press_unsettled(app, 'b', 6)),
    ];
    let mut app = store_backed_tall_chat_app(TURNS);
    for (name, motion) in motions {
        block_nav(&mut app, "G");
        let mut turn = cursor_turn(&app);
        while turn > 0 {
            motion(&mut app);
            app.deliver_load_step();
            motion(&mut app);
            app.settle_window_loads();
            let next = cursor_turn(&app);
            assert!(next < turn, "{name} moved from turn {turn} to {next}");
            app.render_silent();
            assert_eq!(cursor_turn(&app), next, "{name} drifted after it settled");
            turn = next;
        }
    }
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
fn resumed_block_jumps_reveal_blocks_on_the_loaded_window_edge() {
    // Record 31 of 80 is the last one the first loaded window holds, so its
    // reveal needs the window moved past it before the scroll resolves.
    let (mut app, _dir) = resumed_varied_chat_app(80);
    assert_block_jumps_from_rows(&mut app, (220..272).step_by(3), "resumed");
}
