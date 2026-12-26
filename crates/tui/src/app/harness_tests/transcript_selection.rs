use super::display_tools::{run_display_tool, save_swatch};
use super::transcript_scroll::{
    long_transcript_app, mixed_records, transcript_app_of, wheel_transcript,
};
use super::*;
use smelt_edit::RowIndex;

const SELECTION_RECORD_COUNT: usize = 900;

const SELECTION_WIDTH: u16 = 78;

const SELECTION_HEIGHT: u16 = 18;

const SELECTION_SCROLL_UP_STEPS: usize = 60;

const VISIBLE_RECORD_MARKER: &str = "record-";

const VISIBLE_RECORD_MARKER_WIDTH: usize = "record-0000".len();

const VISIBLE_RECORD_HIT_BYTE_OFFSET: usize = 2;

struct VisibleTranscriptWord {
    screen_row: u16,
    screen_col: u16,
    abs_row: RowIndex,
    byte_col: usize,
    text: String,
    visible_lines: Vec<String>,
    materialized_rows: smelt_edit::MaterializedRows,
}

fn visible_transcript_record_word(app: &TestApp) -> VisibleTranscriptWord {
    let win = app.transcript_window();
    let vp = win.viewport.expect("transcript viewport after scroll");
    let materialized = win
        .materialized_rows()
        .expect("the transcript should be row-backed");
    let scroll_top = win.scroll_top();
    let pad_left = win.gutter_pad_left;
    let buf = app.ui_probe().buf(win.buf).expect("transcript buffer");
    let local_scroll = win.local_row(scroll_top) as usize;
    let visible_end = local_scroll
        .saturating_add(vp.rect.height as usize)
        .min(buf.line_count());
    let (line_idx, byte_col, text) = (local_scroll..visible_end)
        .find_map(|idx| {
            let line = buf.get_line(idx)?;
            let byte_col = line.find(VISIBLE_RECORD_MARKER)?;
            let end = byte_col
                .saturating_add(VISIBLE_RECORD_MARKER_WIDTH)
                .min(line.len());
            Some((
                idx,
                byte_col,
                smelt_buffer::text::slice(line, byte_col..end).to_string(),
            ))
        })
        .expect("visible record marker");
    let line = buf.get_line(line_idx).expect("clicked line");
    let hit_col = smelt_buffer::text::byte_to_cell(
        line,
        byte_col.saturating_add(VISIBLE_RECORD_HIT_BYTE_OFFSET),
    ) as u16;
    let abs_row = materialized.absolute_row(line_idx as RowIndex);
    VisibleTranscriptWord {
        screen_row: vp.rect.y + abs_row.saturating_sub(scroll_top) as u16,
        screen_col: vp
            .rect
            .x
            .saturating_add(vp.gutter_width)
            .saturating_add(pad_left)
            .saturating_add(hit_col),
        abs_row,
        byte_col,
        text,
        visible_lines: transcript_viewport_lines(app),
        materialized_rows: materialized,
    }
}

fn assert_visible_word_direct_copy_round_trip(app: &mut TestApp, target: &VisibleTranscriptWord) {
    let direct = app
        .tui
        .read_document_rows(
            crate::app::TRANSCRIPT_WIN,
            smelt_edit::RowsCopy::selection(smelt_edit::DocRange {
                start: smelt_edit::DocPosition {
                    row: target.abs_row,
                    byte_col: target.byte_col,
                },
                end: smelt_edit::DocPosition {
                    row: target.abs_row,
                    byte_col: target.byte_col + target.text.len(),
                },
            }),
        )
        .map(|out| out.kill_ring.text().to_string())
        .unwrap_or_default();
    assert_eq!(
        direct, target.text,
        "direct row copy failed before mouse: abs_row={}, byte_col={}, materialized_rows={:?}, visible_lines={:?}",
        target.abs_row, target.byte_col, target.materialized_rows, target.visible_lines
    );
}

fn click_visible_transcript_word(app: &mut TestApp, target: &VisibleTranscriptWord) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row: target.screen_row,
            column: target.screen_col,
            modifiers: KeyModifiers::empty(),
        })));
    }
}

fn scroll_away_from_tail(app: &mut TestApp) {
    for _ in 0..SELECTION_SCROLL_UP_STEPS {
        wheel_transcript(app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
}

fn expected_vim_inner_word(target: &VisibleTranscriptWord) -> &str {
    target
        .text
        .split('-')
        .next()
        .expect("record marker word before hyphen")
}

pub(super) fn selection_app() -> TestApp {
    long_transcript_app(SELECTION_RECORD_COUNT, SELECTION_WIDTH, SELECTION_HEIGHT)
}

#[test]
fn transcript_double_click_copies_visible_word_after_scroll() {
    let mut app = selection_app();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    scroll_away_from_tail(&mut app);

    let target = visible_transcript_record_word(&app);
    assert_visible_word_direct_copy_round_trip(&mut app, &target);

    for _ in 0..2 {
        click_visible_transcript_word(&mut app, &target);
    }

    let copied = app.tui.clipboard.kill_ring.current().text();
    assert_eq!(
        copied, target.text,
        "visible_lines={:?}",
        target.visible_lines
    );
}

#[test]
fn transcript_vim_iw_copies_visible_word_after_scroll() {
    let mut app = selection_app();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    scroll_away_from_tail(&mut app);

    let target = visible_transcript_record_word(&app);
    assert_visible_word_direct_copy_round_trip(&mut app, &target);
    click_visible_transcript_word(&mut app, &target);
    assert_eq!(
        transcript_row_cursor_row(&app),
        target.abs_row,
        "single click placed cursor on wrong row before viw; visible_lines={:?}",
        target.visible_lines
    );

    for key in ['v', 'i', 'w', 'y'] {
        app.type_char(key);
    }

    let copied = app.tui.clipboard.kill_ring.current().text();
    assert_eq!(
        copied,
        expected_vim_inner_word(&target),
        "visible_lines={:?}",
        target.visible_lines
    );
}

#[test]
fn visual_selection_keeps_its_start_while_rows_above_get_measured() {
    let records = mixed_records(SELECTION_RECORD_COUNT);
    let mut app = transcript_app_of(records.clone(), SELECTION_WIDTH, SELECTION_HEIGHT);
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    for key in ['G', '$', 'v', 'g', 'g', 'y'] {
        app.type_char(key);
        app.render_silent();
    }
    let copied = app.tui.clipboard.kill_ring.current().text().to_string();

    let mut full = crate::app::transcript::TranscriptDocument::from(
        smelt_transcript::transcript_model::BlockHistory::from_block_records(records),
    );
    let theme = app.tui.ui.theme().clone();
    let everything = smelt_edit::DocRange {
        start: Default::default(),
        end: smelt_edit::DocPosition {
            row: RowIndex::MAX,
            byte_col: 0,
        },
    };
    let width = app.tui.transcript_width() as u16;
    let expected = full.copy_range(&app.tui.lua, width, &theme, everything, Default::default());
    assert_eq!(copied, expected.kill_ring.text());
}

#[test]
fn transcript_vim_visual_yank_copies_document_range() {
    let mut app = row_document_transcript_app(100, true);

    app.type_char('g');
    app.type_char('g');
    app.type_char('V');
    app.type_char('6');
    app.type_char('0');
    app.type_char('G');
    app.type_char('y');

    let yank = app.tui.clipboard.kill_ring.current().text();
    assert!(yank.contains("row 000 alpha beta"), "yank was {yank:?}");
    assert!(yank.contains("row 029 alpha beta"), "yank was {yank:?}");
    let now = app.core_probe().clock.instant_now();
    assert!(app.transcript_has_row_selection(now));
    app.feed_one(SourceEvent::Tick(300));
    let now = app.core_probe().clock.instant_now();
    assert!(!app.transcript_has_row_selection(now));
}

#[test]
fn transcript_vim_visual_char_starts_at_cursor() {
    let mut app = row_document_transcript_app(100, true);

    // Move to row 003 (1-indexed in vim, so 0-indexed row 2)
    app.type_char('3');
    app.type_char('G');
    assert_eq!(transcript_row_cursor_row(&app), 2);

    // Enter visual mode
    app.type_char('v');

    // Render and inspect selection highlights
    app.render_silent();
    let win = app.transcript_window();
    let scroll_top = win.scroll_top();
    let row_base = 0;
    let highlights = app.transcript_selection_highlights(scroll_top, row_base, 16);
    // Visual mode includes the character under the cursor, matching nvim.
    let rows: Vec<usize> = highlights.iter().map(|(line, _, _)| *line).collect();
    assert!(
        rows.contains(&2),
        "visual selection should include cursor row 2, got {highlights:?}"
    );

    // Move down one row
    app.type_char('j');
    app.render_silent();
    let highlights = app.transcript_selection_highlights(scroll_top, row_base, 16);
    // Should highlight rows 2
    let rows: Vec<usize> = highlights.iter().map(|(line, _, _)| *line).collect();
    assert!(
        rows.contains(&2),
        "visual selection should include row 2, got rows {rows:?}"
    );
    assert!(
        !rows.contains(&0),
        "visual selection should not include row 0, got rows {rows:?}"
    );

    // Now simulate mouse down while in visual mode.
    // This clears selection_anchor but NOT vim_mode, which used to trigger
    // the fallback path and select the whole buffer.
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: 5,
        column: 10,
        modifiers: crossterm::event::KeyModifiers::empty(),
    })));
    app.render_silent();
    let highlights = app.transcript_selection_highlights(scroll_top, row_base, 16);
    assert!(
        highlights.is_empty(),
        "mouse down after visual should clear selection, got {highlights:?}"
    );
}

#[test]
fn transcript_visual_yank_crosses_image_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_swatch(dir.path());
    let (mut app, _) = run_display_tool(
        TestApp::builder().with_vim(true).build(),
        "show_image",
        &[("file_path", serde_json::json!(path.to_string_lossy()))],
    );
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "after".into(),
    });
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, smelt_edit::VimMode::Normal);
    let lines = transcript_buffer_lines(&app, 30);
    let inside = lines.iter().position(|line| line.contains('▀')).unwrap() + 1;
    let after = lines
        .iter()
        .position(|line| line.contains("after"))
        .unwrap();
    let source = path.to_str().unwrap();
    for (from, to, expected) in [
        (inside, after, format!("{source}\n\nafter")),
        (inside, inside, source.to_owned()),
        (after, inside, format!("{source}\n\nafter")),
    ] {
        move_transcript_cursor_to_row(&mut app, from as _);
        app.type_text(&format!("V{}Gy", to + 1));
        assert_eq!(
            app.tui.clipboard.kill_ring.last_clipboard_write(),
            Some(expected.as_str())
        );
    }
}
