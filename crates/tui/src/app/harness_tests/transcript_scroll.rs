//! Scroll regressions that assert more than the semantic trace oracle. Plain
//! operation sequences live as seeds in `fuzz/seeds/transcript_ops`.

use super::transcript_navigation::transcript_cursor_line;
use super::*;
use crate::app::search::SearchDirection;
use crate::app::test_harness::{TranscriptScrollProbeCommand, TranscriptScrollProbeEdge};
use crate::app::transcript::scroll_trace::TranscriptProjectionTargetTrace;
use crate::app::transcript::scroll_trace::TranscriptRecordTraceRange;
use crate::app::transcript::scroll_trace::TranscriptScrollTraceFrame;
use crate::app::transcript_scroll::TranscriptScrollIntent;
use crate::app::transcript_scroll::TranscriptViewportAnchor;
use crate::smelt_edit::RowIndex;
use protocol::TurnEvent;

fn sparse_app(records: usize, width: u16, height: u16) -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(records, width, height);
    app
}

#[test]
fn sparse_search_candidate_resize_keeps_viewport_on_exact_rows_during_window_loads() {
    let mut app = sparse_app(150, 40, 10);
    for _ in 0..8 {
        app.transcript_scroll_probe_wheel(false, 0);
        app.transcript_scroll_probe_render();
    }
    for record in [31097, 31097, 43385, 31097] {
        app.transcript_scroll_probe_reveal_record(record);
        app.transcript_scroll_probe_render();
    }

    let settled_height = app
        .transcript_window()
        .viewport
        .expect("settled transcript viewport")
        .rect
        .height;
    app.transcript_scroll_probe_resize(57, 23);
    app.render_unsettled_silent();
    let win = app.tui.transcript_win();
    let height = win.viewport.expect("transcript viewport").rect.height;
    let materialized = win
        .materialized_rows()
        .expect("exact rows behind the transcript viewport");
    assert!(materialized.covers_viewport(win.scroll_top(), height));

    app.render_silent();
    assert!(
        app.transcript_window()
            .viewport
            .expect("expanded transcript viewport")
            .rect
            .height
            > settled_height
    );
}

#[test]
fn sparse_search_follow_tail_after_deferred_match_settles() {
    let mut app = sparse_app(380, 40, 10);
    app.transcript_scroll_probe_search_record(65476);
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_follow_tail();
    app.transcript_scroll_probe_render();
    assert!(app.transcript_window().following_tail);
}

#[test]
fn scrollbar_press_at_tail_keeps_tail_viewport_with_offscreen_cursor() {
    let mut app = sparse_app(153, 83, 32);
    let before = app.transcript_window();
    let tail = before.scroll_top();
    let cursor_row = before.document_view_state().cursor.row;
    assert!(before.is_following_tail());
    assert!(
        cursor_row < tail,
        "cursor {cursor_row} is above tail {tail}"
    );
    let lines_before = app.transcript_viewport_lines();

    let last_row = before.viewport.expect("transcript viewport").rect.height - 1;
    app.transcript_scroll_probe_start_scrollbar_drag(last_row);
    app.render_unsettled_silent();

    let after = app.transcript_window();
    assert_eq!(after.scroll_top(), tail);
    assert!(after.is_following_tail());
    assert_eq!(app.transcript_viewport_lines(), lines_before);
}

#[test]
fn sparse_search_repeats_land_on_the_matching_row() {
    let mut app = sparse_app(128, 80, 16);
    app.transcript_scroll_probe_search_common_text();
    app.transcript_scroll_probe_render();

    for step in 0..32 {
        if step % 7 == 0 {
            let width = if step % 14 == 0 { 40 } else { 129 };
            app.transcript_scroll_probe_resize(width, 16);
            app.transcript_scroll_probe_render();
        }
        app.transcript_scroll_probe_repeat_search(step % 5 == 0);
        app.transcript_scroll_probe_render();
    }
}

#[test]
fn sparse_coalesced_wheel_trace_sets_visible_movement_bound() {
    let mut app = sparse_app(256, 77, 15);
    app.transcript_scroll_probe_reveal_record(65535);
    app.transcript_scroll_probe_render();
    for _ in 0..2 {
        app.transcript_scroll_probe_search_common_text();
        app.transcript_scroll_probe_render();
    }
    for _ in 0..2 {
        app.transcript_scroll_probe_repeat_search(true);
        app.transcript_scroll_probe_render();
    }
    for _ in 0..5 {
        app.transcript_scroll_probe_search_common_text();
        app.transcript_scroll_probe_render();
    }
    for _ in 0..3 {
        app.transcript_scroll_probe_repeat_search(true);
        app.transcript_scroll_probe_render();
    }
    app.transcript_scroll_probe_search_common_text();
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_follow_tail();
    app.transcript_scroll_probe_render();
    for _ in 0..2 {
        app.transcript_scroll_probe_repeat_search(true);
        app.transcript_scroll_probe_render();
    }
    for _ in 0..2 {
        app.transcript_scroll_probe_search_common_text();
        app.transcript_scroll_probe_render();
    }
    for _ in 0..12 {
        for _ in 0..8 {
            app.transcript_scroll_probe_wheel(true, 11);
        }
        app.transcript_scroll_probe_render();
    }
    for _ in 0..4 {
        app.transcript_scroll_probe_search_common_text();
        app.transcript_scroll_probe_render();
    }
    app.transcript_scroll_probe_no_input_render();
    app.transcript_scroll_probe_repeat_search(true);
    app.transcript_scroll_probe_render();
}

#[test]
fn sparse_zero_net_mixed_wheel_allows_sparse_reanchor() {
    let mut app = sparse_app(502, 40, 10);
    for _ in 0..8 {
        app.transcript_scroll_probe_wheel(true, 121);
        app.transcript_scroll_probe_render();
    }
    app.transcript_scroll_probe_search_record(31097);
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_search_record(31097);
    app.transcript_scroll_probe_render();
    for _ in 0..12 {
        app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::MoveUp);
        app.transcript_scroll_probe_render();
    }
    for _ in 0..3 {
        app.transcript_scroll_probe_no_input_render();
    }
    app.transcript_scroll_probe_drag_select(65, 65, 65);
    app.transcript_scroll_probe_render();
    for _ in 0..6 {
        for _ in 0..12 {
            app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::HalfPageUp);
            app.transcript_scroll_probe_render();
        }
    }
    for _ in 0..12 {
        app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::JumpBottom);
        app.transcript_scroll_probe_render();
    }
    for _ in 0..3 {
        for _ in 0..12 {
            app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::HalfPageUp);
            app.transcript_scroll_probe_render();
        }
    }
    for _ in 0..4 {
        app.transcript_scroll_probe_wheel(true, 117);
        app.transcript_scroll_probe_wheel(false, 117);
    }
    app.transcript_scroll_probe_render();
}

#[test]
fn sparse_preserve_reanchors_after_record_window_rotation() {
    let mut app = sparse_app(113, 89, 15);
    app.transcript_scroll_probe_start_edge_drag(TranscriptScrollProbeEdge::Bottom);
    app.transcript_scroll_probe_render();
    for _ in 0..12 {
        app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::MoveUp);
        app.transcript_scroll_probe_render();
    }
    let viewport_rows = app
        .tui
        .transcript_win()
        .viewport
        .map(|viewport| viewport.rect.height)
        .unwrap_or(1);
    let width = app.tui.transcript_width() as u16;
    assert!(!app
        .tui
        .conversation
        .transcript_mut()
        .activate_record_window_for_block_idx(width, 32, viewport_rows));
    app.transcript_scroll_probe_render();
}

#[test]
fn transcript_pinned_bottom_resize_click_selects_clicked_row_without_tail_snap() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = row_document_transcript_app(180, false);
    app.follow_transcript_tail();
    app.render_silent();
    assert!(app.transcript_window().following_tail);

    app.set_terminal_size(80, 12);
    app.render_silent();
    assert!(app.transcript_window().following_tail);

    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport after resize");
    let click_row = vp.rect.y.saturating_add(2);
    let click_col = vp.rect.x.saturating_add(vp.gutter_width).saturating_add(3);
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: click_row,
        column: click_col,
        modifiers: KeyModifiers::empty(),
    };
    let expected = app
        .document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, mouse)
        .expect("clicked transcript row");
    let scroll_before = app.transcript_window().scroll_top;

    app.feed_one(SourceEvent::Term(Event::Mouse(mouse)));

    assert!(
        !app.transcript_window().following_tail,
        "click selection must break tail-follow before the next projection"
    );
    assert_eq!(
        app.transcript_window().scroll_top,
        scroll_before,
        "mouse down should not move the transcript before projection"
    );
    assert_eq!(transcript_row_cursor_row(&app), expected.row);

    app.render_silent();

    assert!(
        !app.transcript_window().following_tail,
        "selection must stay pinned after projection"
    );
    assert_eq!(
        app.transcript_window().scroll_top,
        scroll_before,
        "selection projection snapped away from the clicked viewport"
    );
    assert_eq!(transcript_row_cursor_row(&app), expected.row);
}

#[test]
fn transcript_scroll_state_does_not_request_tail_repin_when_pinned_at_bottom() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = row_document_transcript_app(180, false);
    app.follow_transcript_tail();
    app.render_silent();
    assert!(app.transcript_window().following_tail);

    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: vp.rect.bottom().saturating_sub(2),
        column: vp.rect.x.saturating_add(vp.gutter_width).saturating_add(3),
        modifiers: KeyModifiers::empty(),
    })));
    assert!(
        !app.transcript_window().following_tail,
        "selection click should pin the transcript even at bottom"
    );

    assert!(app.run_lua(
        r#"
        local scroll = assert(smelt.transcript.win:scroll())
        _G.transcript_scroll_at_bottom = scroll.at_bottom
        _G.transcript_scroll_needs_tail_repin = scroll.needs_tail_repin
        _G.transcript_scroll_follow = scroll.follow
        "#
    ));
    let globals = app.lua_probe().lua.globals();
    assert!(
        globals
            .get::<bool>("transcript_scroll_at_bottom")
            .expect("transcript at_bottom global"),
        "clicked bottom-pinned transcript should still report at_bottom"
    );
    assert!(
        !globals
            .get::<bool>("transcript_scroll_follow")
            .expect("transcript follow global"),
        "test setup should exercise pinned-not-following state"
    );
    assert!(
        !globals
            .get::<bool>("transcript_scroll_needs_tail_repin")
            .expect("transcript needs_tail_repin global"),
        "bottom pill state should stay false when the viewport is already at bottom"
    );
}

#[test]
fn cursor_only_click_reuses_the_retained_row_tape() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = row_document_transcript_app(80, false);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: vp.rect.y.saturating_add(2),
        column: vp.rect.x.saturating_add(vp.gutter_width).saturating_add(3),
        modifiers: KeyModifiers::empty(),
    })));
    app.render_silent();

    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    assert!(!frames.is_empty(), "the click should paint a frame");
    assert!(
        frames.iter().all(|frame| frame.retained),
        "a click that only moves the cursor should not project again: {frames:?}"
    );
}

#[test]
fn resumed_sparse_tail_projection_covers_initial_viewport() {
    let (app, _dir) = resumed_heterogeneous_transcript_app(256, 40, 21);
    let window = app.transcript_window();
    let rows = window
        .materialized_rows
        .expect("resumed transcript should be row-materialized");
    let viewport_rows = window.viewport.expect("transcript viewport").rect.height;

    assert!(
        rows.clamped_scroll.saturating_add(viewport_rows.into())
            <= rows.row_base.saturating_add(rows.materialized_rows),
        "materialized transcript rows should cover the initial viewport: {rows:?}"
    );
}

#[test]
fn transcript_fast_scroll_jump_bottom_then_click_preserves_bottom_viewport() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (mut app, _dir) = resumed_heterogeneous_transcript_app(320, 78, 18);

    for _ in 0..180 {
        wheel_transcript(&mut app, MouseEventKind::ScrollUp);
        app.render_silent();
    }

    app.type_char('G');
    app.render_silent();
    let bottom_scroll = app.transcript_window().scroll_top;
    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: vp.rect.bottom().saturating_sub(2),
        column: vp.rect.x.saturating_add(vp.gutter_width).saturating_add(3),
        modifiers: KeyModifiers::empty(),
    };
    let expected = app
        .document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, mouse)
        .expect("clicked bottom transcript row");

    app.feed_one(SourceEvent::Term(Event::Mouse(mouse)));
    app.render_silent();

    let after_scroll = app.transcript_window().scroll_top;
    let after_cursor = transcript_row_cursor_row(&app);
    assert_eq!(
        after_cursor, expected.row,
        "bottom click cursor resolved to wrong row after fast sparse scroll"
    );
    assert_eq!(
        after_scroll, bottom_scroll,
        "bottom click teleported transcript after fast sparse scroll"
    );
}

#[test]
fn resumed_sparse_bottom_click_keeps_clicked_row_and_viewport() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (mut app, _dir) = resumed_heterogeneous_transcript_app(120, 60, 14);
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);
    app.set_transcript_scroll_trace_for_harness(true);

    app.type_char('G');
    app.render_silent();

    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let click_row = vp.rect.bottom().saturating_sub(1);
    let click_col = vp.rect.x.saturating_add(vp.gutter_width).saturating_add(3);
    let rel_row = click_row.saturating_sub(vp.rect.y) as crate::smelt_edit::RowIndex;
    let before_scroll = app.transcript_window().scroll_top;
    let total_rows = app
        .transcript_window()
        .materialized_rows()
        .expect("resumed transcript should be row-materialized")
        .total_rows;
    let expected_row = before_scroll
        .saturating_add(rel_row)
        .min(total_rows.saturating_sub(1));

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: click_row,
        column: click_col,
        modifiers: KeyModifiers::empty(),
    })));

    assert_eq!(
        app.transcript_window().scroll_top,
        before_scroll,
        "mouse down should not scroll the resumed transcript"
    );
    assert_eq!(
        transcript_row_cursor_row(&app),
        expected_row,
        "mouse down should put the cursor on the clicked transcript row"
    );
}

#[test]
fn resumed_heterogeneous_sparse_wheel_scroll_up_keeps_visible_records_monotonic() {
    let count = 600;
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(count, 78, 18);
    app.fixed_wheel(3);
    let loaded = app
        .conversation_probe()
        .transcript()
        .history()
        .block_records()
        .len();
    assert!(
        loaded < count / 2,
        "resume test must stay sparse, loaded={loaded}, count={count}"
    );

    let initial = first_visible_record_index(&app).expect("initial visible record marker");
    let mut earliest = initial;
    for step in 0..140 {
        let before = transcript_viewport_lines(&app);
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        assert_viewport_shifted_up_rows(step, &before, &after, 3);
        let current = first_visible_record_index(&app).unwrap_or_else(|| {
            panic!(
                "step {step} rendered no visible record marker: scroll={}, lines={after:?}",
                app.transcript_window().scroll_top
            )
        });
        earliest = earliest.min(current);
    }

    assert!(
        earliest < initial,
        "wheel scroll never reached an earlier record: initial={initial}, earliest={earliest}"
    );
}

#[test]
fn first_resumed_wheel_after_tiny_initial_layout_moves_exact_rows() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(700, 78, 1);
    app.fixed_wheel(3);
    app.set_transcript_scroll_trace_for_harness(true);
    app.set_terminal_size(78, 18);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let extent_reads = app
        .tui
        .conversation
        .transcript()
        .extent_store_read_count_for_harness();
    let before = transcript_viewport_lines(&app);
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    let after = transcript_viewport_lines(&app);

    assert_viewport_shifted_up_rows(0, &before, &after, 3);
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.last().expect("first resumed wheel trace frame");
    assert_eq!(
        app.tui
            .conversation
            .transcript()
            .extent_store_read_count_for_harness(),
        extent_reads,
        "first resumed wheel after a tiny layout read the source-space extent index: {frame:?}"
    );
    assert_eq!(
        frame.scroll_intent,
        TranscriptScrollIntent::UserDelta { rows: -3 }
    );
    assert!(
        !frame.placeholder_rows_visible,
        "first wheel exposed sparse placeholders: {frame:?}"
    );
    assert!(
        matches!(
            frame.viewport_anchor_after,
            Some(TranscriptViewportAnchor::Content { .. })
        ),
        "first wheel did not finish on a semantic content anchor: {frame:?}"
    );

    app.set_terminal_size(78, 1);
    app.render_silent();
    app.set_terminal_size(78, 18);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();
    let extent_reads = app
        .tui
        .conversation
        .transcript()
        .extent_store_read_count_for_harness();
    let before = transcript_viewport_lines(&app);
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    let after = transcript_viewport_lines(&app);
    assert_viewport_shifted_up_rows(1, &before, &after, 3);
    assert_eq!(
        app.tui
            .conversation
            .transcript()
            .extent_store_read_count_for_harness(),
        extent_reads,
        "first wheel after a transient layout read the source-space extent index"
    );
    let frame = app
        .take_transcript_scroll_trace_frames_for_harness()
        .into_iter()
        .last()
        .expect("post-transient wheel trace frame");
    assert!(
        matches!(
            frame.viewport_anchor_after,
            Some(TranscriptViewportAnchor::Content { .. })
        ),
        "post-transient wheel did not finish on a semantic content anchor: {frame:?}"
    );
}

#[test]
fn resumed_sparse_width_resize_keeps_content_anchor_identity() {
    let count = 260;
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(count, 120, 32);
    let loaded = app
        .conversation_probe()
        .transcript()
        .history()
        .block_records()
        .len();
    assert!(loaded < count, "resize regression must start sparse");
    app.set_transcript_scroll_trace_for_harness(true);

    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    app.set_terminal_size(32, 32);
    app.render_silent();
    let frame = app
        .take_transcript_scroll_trace_frames_for_harness()
        .into_iter()
        .find(|frame| {
            matches!(
                frame.scroll_intent,
                TranscriptScrollIntent::ResizeReflow { .. }
            )
        })
        .expect("resize reflow trace frame");
    assert!(
        matches!(
            frame.projection_target,
            TranscriptProjectionTargetTrace::StableRowDelta { .. }
        ),
        "sparse resize must carry the semantic anchor directly: {frame:?}"
    );

    let Some(TranscriptViewportAnchor::Content {
        record_index: before_record,
        block_id: before_block,
        ..
    }) = frame.viewport_anchor_before
    else {
        panic!("resize setup did not start from a content anchor: {frame:?}");
    };
    let Some(TranscriptViewportAnchor::Content {
        record_index: after_record,
        block_id: after_block,
        ..
    }) = frame.viewport_anchor_after
    else {
        panic!("resize lost the content anchor: {frame:?}");
    };
    assert_eq!(
        (after_record, after_block),
        (before_record, before_block),
        "resize reflow moved to a different content identity: {frame:?}"
    );
}

#[test]
fn resumed_sparse_page_delta_moves_one_viewport_without_extent_reads() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(700, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let before_scroll = app.transcript_window().scroll_top;
    let before_lines = transcript_viewport_lines(&app);
    let viewport_rows = app
        .transcript_window()
        .viewport
        .expect("resumed transcript viewport")
        .rect
        .height
        .max(1);
    let extent_reads = app
        .tui
        .conversation
        .transcript()
        .extent_store_read_count_for_harness();

    app.record_transcript_scroll_intent(
        "page_up",
        TranscriptScrollIntent::UserDelta {
            rows: -(viewport_rows as isize),
        },
        before_scroll,
    );
    app.render_silent();
    let frame = app
        .take_transcript_scroll_trace_frames_for_harness()
        .into_iter()
        .last()
        .expect("page delta trace frame");

    assert!(
        !transcript_viewport_lines(&app).contains(&before_lines[1]),
        "page delta did not move a whole viewport: {frame:?}"
    );
    assert_eq!(
        app.tui
            .conversation
            .transcript()
            .extent_store_read_count_for_harness(),
        extent_reads,
        "local page delta read the source-space extent index"
    );
    assert_eq!(
        frame.scroll_intent,
        TranscriptScrollIntent::UserDelta {
            rows: -(viewport_rows as isize),
        }
    );
    assert_eq!(
        frame.projection_target,
        TranscriptProjectionTargetTrace::StableRowDelta {
            row: before_scroll,
            delta: -(viewport_rows as isize),
        },
        "page delta did not target one exact viewport on the local tape"
    );
    assert!(
        !frame.placeholder_rows_visible,
        "page delta exposed sparse placeholders: {frame:?}"
    );

    let after_scroll = app.transcript_window().scroll_top;
    app.record_transcript_scroll_intent(
        "page_down",
        TranscriptScrollIntent::UserDelta {
            rows: viewport_rows as isize,
        },
        after_scroll,
    );
    app.render_silent();
    assert_eq!(
        transcript_viewport_lines(&app),
        before_lines,
        "page up then down did not return to the same content"
    );
}

#[test]
fn resumed_session_wheel_moves_exact_visible_rows_end_to_end() {
    let guard = test_home_guard();
    let session_id = {
        let mut app = TestApp::builder().build_with_test_home_guard(&guard);
        for index in 0..700 {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!(
                    "record-{index:04} assistant paragraph\n\n```rust\nlet value = {index};\n```\n{}",
                    "variable wrapped content ".repeat(index % 23),
                )
                .into(),
            });
        }
        app.save_session_and_flush();
        app.session_snapshot().id.clone()
    };

    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(78, 18);
    app.load_session_by_id(&session_id);
    app.fixed_wheel(3);
    app.focus_transcript();
    app.render_silent();

    for step in 0..120 {
        let before = transcript_viewport_lines(&app);
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        assert_viewport_shifted_up_rows(step, &before, &after, 3);
    }

    for step in 0..120 {
        let before = transcript_viewport_lines(&app);
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        assert_viewport_shifted_down_rows(step, &before, &after, 3);
    }
}

#[test]
fn resumed_sparse_wheel_moves_exact_visible_rows_across_pages() {
    use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    app.fixed_wheel(3);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();
    let extent_reads = app
        .tui
        .conversation
        .transcript()
        .extent_store_read_count_for_harness();
    let mut window_switches = 0;

    for kind in [ScrollUp, ScrollDown] {
        for step in 0..500 {
            let before = transcript_viewport_lines(&app);
            wheel_transcript(&mut app, kind);
            app.render_silent();
            let after = transcript_viewport_lines(&app);
            if kind == ScrollUp {
                assert_viewport_shifted_up_rows(step, &before, &after, 3);
            } else {
                assert_viewport_shifted_down_rows(step, &before, &after, 3);
            }
            window_switches += app
                .take_transcript_scroll_trace_frames_for_harness()
                .iter()
                .filter(|frame| frame.active_record_range_before != frame.active_record_range_after)
                .count();
        }
    }
    assert!(
        app.tui
            .conversation
            .transcript().extent_store_read_count_for_harness()
            <= extent_reads + 3 * window_switches,
        "local wheel movement read the extent index beyond one prefix pair and one record batch per window"
    );
}

#[test]
fn resumed_sparse_scroll_up_reports_tail_repin_needed() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);
    let bottom_scroll = app.transcript_window().scroll_top;
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    assert!(app.run_lua(
        r#"
        local scroll = assert(smelt.transcript.win:scroll())
        _G.transcript_scroll_at_bottom = scroll.at_bottom
        _G.transcript_scroll_needs_tail_repin = scroll.needs_tail_repin
        _G.transcript_scroll_follow = scroll.follow
        _G.transcript_scroll_top = scroll.top
        _G.transcript_scroll_max = scroll.max
        "#
    ));
    let globals = app.lua_probe().lua.globals();
    assert!(
        !globals
            .get::<bool>("transcript_scroll_follow")
            .expect("transcript follow global"),
        "wheel up should leave tail-follow mode"
    );
    assert!(
        !globals
            .get::<bool>("transcript_scroll_at_bottom")
            .expect("transcript at_bottom global"),
        "wheel up should report off-bottom: bottom={bottom_scroll}, top={:?}, max={:?}, needs_tail_repin={:?}",
        globals.get::<u64>("transcript_scroll_top"),
        globals.get::<u64>("transcript_scroll_max"),
        globals.get::<bool>("transcript_scroll_needs_tail_repin")
    );
    assert!(
        globals
            .get::<bool>("transcript_scroll_needs_tail_repin")
            .expect("transcript needs_tail_repin global"),
        "wheel up should show the jump-to-bottom pill: top={:?}, max={:?}",
        globals.get::<u64>("transcript_scroll_top"),
        globals.get::<u64>("transcript_scroll_max")
    );
}

#[test]
fn resumed_sparse_jump_to_bottom_after_scroll_up_renders_tail() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);

    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    let before_tail_command = app.transcript_window().scroll_top;
    assert!(
        app.run_lua("smelt.transcript.follow_tail()"),
        "jump-to-bottom lua command should succeed"
    );
    assert_eq!(
        app.transcript_window().scroll_top,
        before_tail_command,
        "transcript tail command should wait for projection instead of jumping to a sparse estimated row"
    );
    app.render_silent();

    let lines = transcript_viewport_lines(&app);
    assert!(
        lines.iter().any(|line| line.contains("record-025")),
        "jump-to-bottom should render tail records instead of an empty transcript: scroll={}, lines={lines:?}",
        app.transcript_window().scroll_top
    );
    assert!(
        app.transcript_window().following_tail,
        "jump-to-bottom should restore tail-follow"
    );
}

#[test]
fn resumed_sparse_transcript_reaches_exact_bottom_while_bash_output_streams() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);
    assert!(app.run_lua("smelt.settings.transcript = { view = { tools = { bash = 'expanded' } } }"));
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "streaming-bash-scroll".to_string();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([(
                "command".into(),
                serde_json::json!("cargo test --workspace"),
            )]),
            called_at_ms: 0,
        },
    )));
    for line in 0..12 {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line: format!("initial streaming output line {line:02}"),
            },
        )));
        app.render_silent();
    }

    for _ in 0..4 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
    assert!(!app.transcript_window().following_tail);

    for line in 12..96 {
        // Scroll faster than the one new output row per event.
        app.feed_one(SourceEvent::Tick(20));
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line: format!("continued streaming output line {line:02}"),
            },
        )));
        app.render_silent();
        if app.transcript_window().following_tail {
            break;
        }
    }

    assert_transcript_window_at_tail(&app, "streaming bash output");
    let before_append = app.transcript_window();
    let before_append_total_rows = before_append
        .viewport
        .expect("streaming transcript viewport before append")
        .total_rows;

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id,
            call_id,
            line: "output appended after reaching the tail".into(),
        },
    )));
    app.render_silent();
    assert_transcript_window_at_tail(&app, "new streaming bash output");

    let after_append = app.transcript_window();
    let viewport = after_append
        .viewport
        .expect("streaming transcript viewport after append");
    assert!(
        viewport.total_rows > before_append_total_rows,
        "streamed output should extend the transcript after tail-follow is restored: before={before_append:#?}, after={after_append:#?}"
    );
    assert!(
        after_append.scroll_top > before_append.scroll_top,
        "tail-follow should advance with newly streamed output: before={before_append:#?}, after={after_append:#?}"
    );
    let metrics = viewport
        .scrollbar
        .expect("streaming transcript scrollbar")
        .metrics(viewport.scroll_top);
    assert_eq!(
        metrics.thumb_top, metrics.max_thumb_top,
        "streaming transcript scrollbar thumb should reach the bottom"
    );
    assert!(
        app.ui_probe()
            .named_win("smelt.scroll_pills.bottom.win")
            .is_none(),
        "jump-to-bottom pill should hide at the streaming transcript tail"
    );
}

fn assert_transcript_window_at_tail(app: &TestApp, label: &str) {
    let win = app.transcript_window();
    let viewport = win.viewport.expect("transcript viewport");
    let max_scroll = viewport
        .total_rows
        .saturating_sub(RowIndex::from(viewport.rect.height.max(1)));
    assert!(
        win.following_tail,
        "{label} should pin the transcript at semantic tail: {win:#?}"
    );
    assert_eq!(
        win.scroll_top, max_scroll,
        "{label} should resolve to the exact bottom viewport: {win:#?}"
    );
}

fn transcript_vim_tail_is_settled(app: &TestApp) -> bool {
    let window = app.transcript_window();
    let Some(viewport) = window.viewport else {
        return false;
    };
    let max_scroll = viewport
        .total_rows
        .saturating_sub(RowIndex::from(viewport.rect.height.max(1)));
    let expected_cursor_row = window
        .scroll_top
        .saturating_add(RowIndex::from(viewport.rect.height.saturating_sub(1)))
        .min(viewport.total_rows.saturating_sub(1));
    window.following_tail
        && window.scroll_top == max_scroll
        && window.row_cursor.map(|cursor| cursor.row) == Some(expected_cursor_row)
}

fn settle_transcript_vim_tail(app: &mut TestApp) {
    const MAX_PROJECTION_FRAMES: usize = 16;

    for _ in 0..MAX_PROJECTION_FRAMES {
        app.render_silent();
        if transcript_vim_tail_is_settled(app) {
            return;
        }
    }
    panic!(
        "vim G did not settle at the exact transcript tail after {MAX_PROJECTION_FRAMES} frames: {:?}",
        app.transcript_window()
    );
}

fn assert_transcript_tail_follows_append(app: &mut TestApp, label: &str) {
    assert_transcript_window_at_tail(app, label);
    let append_marker = format!("tail-follow append via {label}");
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: append_marker.clone().into(),
    });
    app.render_silent();
    let lines = transcript_viewport_lines(app);
    assert_transcript_window_at_tail(app, label);
    assert!(
        lines.iter().any(|line| line.contains(&append_marker)),
        "{label} did not follow appended tail content: {lines:?}"
    );
}

#[test]
fn resumed_sparse_vim_g_after_gg_pins_semantic_tail() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    prepare_transcript_burst_app(&mut app);

    jump_transcript_top(&mut app);
    app.type_char('G');
    let pending_tail_marker = "tail content appended while G is pending";
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: pending_tail_marker.into(),
    });
    settle_transcript_vim_tail(&mut app);

    let lines = transcript_viewport_lines(&app);
    assert!(
        lines.iter().any(|line| line.contains(pending_tail_marker)),
        "vim G after gg did not include content appended before projection: {lines:?}"
    );
    assert_transcript_tail_follows_append(&mut app, "vim G after gg");
}

#[derive(Clone, Copy, Debug)]
enum TranscriptTailInput {
    MouseWheel,
    DownArrow,
    CtrlD,
    PageDown,
}

impl TranscriptTailInput {
    fn press(self, app: &mut TestApp) {
        match self {
            Self::MouseWheel => wheel_transcript(app, crossterm::event::MouseEventKind::ScrollDown),
            Self::DownArrow => app.press(KeyCode::Down),
            Self::CtrlD => app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Self::PageDown => app.press(KeyCode::PageDown),
        }
    }
}

#[test]
fn resumed_sparse_downward_inputs_pin_and_follow_semantic_tail() {
    for input in [
        TranscriptTailInput::MouseWheel,
        TranscriptTailInput::DownArrow,
        TranscriptTailInput::CtrlD,
        TranscriptTailInput::PageDown,
    ] {
        let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);
        app.configure_transcript_vim(true, VimMode::Normal);
        for _ in 0..8 {
            wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
            app.render_silent();
        }
        assert!(
            !app.transcript_window().following_tail,
            "{input:?} setup should leave tail-follow mode"
        );

        for _ in 0..160 {
            input.press(&mut app);
            app.render_silent();
            if app.transcript_window().following_tail {
                break;
            }
        }
        assert_transcript_tail_follows_append(&mut app, &format!("{input:?}"));
    }
}

#[test]
fn resumed_sparse_scroll_down_to_tail_hides_jump_to_bottom() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);
    app.fixed_wheel(3);

    for _ in 0..140 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
    assert!(
        !app.transcript_window().following_tail,
        "test setup should leave tail-follow"
    );

    for step in 0..200 {
        let before = transcript_viewport_lines(&app);
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        if app.transcript_window().following_tail {
            assert_viewport_shifted_down_at_most_rows(step, &before, &after, 3);
            break;
        }
        assert_viewport_shifted_down_rows(step, &before, &after, 3);
    }
    assert!(
        app.transcript_window().following_tail,
        "wheel down should eventually reach semantic tail"
    );
    assert!(app.run_lua(
        r#"
        local scroll = assert(smelt.transcript.win:scroll())
        _G.transcript_scroll_at_bottom = scroll.at_bottom
        _G.transcript_scroll_needs_tail_repin = scroll.needs_tail_repin
        "#
    ));
    let globals = app.lua_probe().lua.globals();
    assert!(
        globals
            .get::<bool>("transcript_scroll_at_bottom")
            .expect("transcript at_bottom global"),
        "tail should report at_bottom"
    );
    assert!(
        !globals
            .get::<bool>("transcript_scroll_needs_tail_repin")
            .expect("transcript needs_tail_repin global"),
        "jump-to-bottom pill should hide at semantic tail"
    );
}

#[test]
fn committed_view_previous_user_includes_block_containing_viewport_top() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "older user target".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "older assistant response".into(),
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: (0..24)
            .map(|line| format!("CURRENT USER line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: (0..40)
            .map(|line| format!("tail assistant line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    });
    app.render_silent();
    app.focus_prompt();
    app.reload_lua();
    app.render_silent();

    assert!(app.reveal_transcript_record_block(2, 0, false));
    app.render_silent();
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    app.render_silent();

    let visible = transcript_viewport_lines(&app);
    assert!(
        visible
            .iter()
            .take(6)
            .any(|line| line.contains("CURRENT USER line 03")),
        "viewport top should be inside the current user block: {visible:?}"
    );
    assert!(
        visible
            .iter()
            .all(|line| !line.contains("CURRENT USER line 00")),
        "current user first line should be above the viewport: {visible:?}"
    );
    assert!(app.run_lua(
        r#"
        local view = assert(smelt.transcript.view())
        local target = assert(view:previous_block({ role = "user" }))
        _G.committed_previous_user = target.first_line
        "#
    ));
    assert_eq!(
        app.lua_probe()
            .lua
            .globals()
            .get::<String>("committed_previous_user")
            .expect("committed previous-user label"),
        "CURRENT USER line 00"
    );

    let label = top_scroll_pill_label(&app).expect("top pill label");
    assert!(label.contains("CURRENT USER line 00"));
    assert!(!label.contains("older user target"));
}

#[test]
fn scroll_pill_clicks_jump_to_previous_user_then_back_to_tail() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    fn click_named_window(app: &mut TestApp, name: &str) {
        let win = app
            .ui_probe()
            .named_win(name)
            .unwrap_or_else(|| panic!("missing {name}"));
        let rect = app
            .ui_probe()
            .split_rect(win)
            .or_else(|| {
                app.ui_probe()
                    .win(win)
                    .and_then(|win| win.viewport.map(|viewport| viewport.rect))
            })
            .unwrap_or_else(|| panic!("missing rect for {name}"));
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                kind,
                row: rect.y,
                column: rect.x,
                modifiers: KeyModifiers::empty(),
            })));
        }
    }

    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(true)
        .build();
    app.set_terminal_size(100, 24);
    for i in 0..120 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
            text: format!("user target {i:03}"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        let content = if i == 119 {
            (0..48)
                .map(|line| format!("final assistant line {line:02}"))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            format!("assistant response {i:03}")
        };
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: content.into(),
        });
    }
    app.render_silent();
    app.focus_transcript();
    app.type_char('G');
    app.render_silent();
    app.render_silent();
    let tail_scroll = app.transcript_window().scroll_top;

    click_named_window(&mut app, "smelt.scroll_pills.top.win");
    app.render_silent();
    app.render_silent();
    assert!(app.transcript_window().scroll_top < tail_scroll);
    let visible = transcript_viewport_lines(&app);
    assert!(
        visible
            .iter()
            .take(3)
            .any(|line| line.contains("user target 119")),
        "previous-user pill did not align its target: {visible:?}"
    );

    click_named_window(&mut app, "smelt.scroll_pills.bottom.win");
    app.render_silent();
    assert!(app.transcript_window().following_tail);
    assert!(app.transcript_window().scroll_top >= tail_scroll);
}

#[test]
fn tail_clamped_user_reveal_keeps_top_pill_on_the_viewport_top_message() {
    let mut app = user_answer_transcript_app(12, 1);
    app.type_char('g');
    app.type_char('g');
    app.render_silent();

    let record_index = 22;
    let block_id = app.conversation_probe().transcript().history().window()[record_index];
    assert!(app
        .tui
        .reveal_transcript_target_at_top(record_index, block_id, 1, false));
    app.render_silent();
    let lines = transcript_viewport_lines(&app);
    let target_row = lines
        .iter()
        .position(|line| line.contains("user target 011"))
        .unwrap_or_else(|| panic!("last user message not revealed: {lines:?}"));
    assert!(
        target_row > 2,
        "fixture must clamp the reveal at the tail: {lines:?}"
    );
    let after_reveal = top_scroll_pill_label(&app);

    app.render_silent();
    assert_eq!(
        after_reveal,
        top_scroll_pill_label(&app),
        "top pill switched messages after a tail-clamped reveal: {lines:?}"
    );
}

#[test]
fn clear_command_resets_scrolled_transcript_view() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 80, 16);
    for _ in 0..4 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
    app.focus_prompt();
    app.render_silent();

    let before = app.transcript_window();
    assert!(!before.following_tail);
    assert!(before
        .viewport
        .expect("transcript viewport")
        .scrollbar
        .is_some());
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.top.win")
        .is_some());
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.bottom.win")
        .is_some());

    app.type_text("/clear");
    app.press(KeyCode::Enter);
    app.render_silent();

    let after = app.transcript_window();
    assert_eq!(after.scroll_top, 0);
    assert!(after.following_tail, "cleared transcript: {after:#?}");
    let viewport = after.viewport.expect("cleared transcript viewport");
    assert!(viewport.total_rows <= viewport.rect.height.into());
    assert!(viewport.scrollbar.is_none());
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.top.win")
        .is_none());
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.bottom.win")
        .is_none());
}

#[test]
fn tall_write_file_expands_with_enter_and_scrolls_at_deep_offsets() {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(true)
        .build();
    app.set_terminal_size(100, 24);
    for i in 0..20 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("before write {i:02}").into(),
        });
    }
    let content = (0..600)
        .map(|i| format!("pub fn generated_{i:03}() -> usize {{ {i} }}"))
        .collect::<Vec<_>>()
        .join("\n");
    let invocation_id = app.start_tool(
        "tall-write-correctness".into(),
        "write_file".into(),
        protocol::StyledLines::from_plain("write generated/tall.rs"),
        std::collections::HashMap::from([
            ("file_path".into(), serde_json::json!("generated/tall.rs")),
            ("content".into(), serde_json::json!(content)),
        ]),
    );
    app.finish_tool(
        invocation_id,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        None,
        Some(std::time::Duration::from_millis(50)),
    );
    for i in 0..20 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("after write {i:02}").into(),
        });
    }
    app.render_silent();
    app.focus_transcript();
    assert!(app.run_lua("smelt.transcript.fold('all', 'close')"));
    assert!(app.reveal_transcript_record_block(20, 0, true));
    app.render_silent();
    let collapsed_rows = transcript_total_rows(&app);
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);
    app.type_text("Vy");
    let title = app
        .core_probe()
        .clipboard
        .kill_ring
        .last_clipboard_write()
        .unwrap()
        .to_owned();
    assert!(
        title.contains("tall.rs") && !title.contains("generated_"),
        "{title:?}"
    );

    app.press(KeyCode::Enter);
    app.render_silent();
    let expanded_rows = transcript_total_rows(&app);
    assert!(
        expanded_rows > collapsed_rows + 500,
        "write_file did not expand retained content: collapsed={collapsed_rows}, expanded={expanded_rows}"
    );
    let title_row = transcript_row_cursor_row(&app);
    app.type_text("5jVy");
    let body = app
        .core_probe()
        .clipboard
        .kill_ring
        .last_clipboard_write()
        .unwrap();
    assert!(
        body.contains("generated_") && !body.contains('\n'),
        "{body:?}"
    );
    app.type_text("5kVy");
    assert_eq!(transcript_row_cursor_row(&app), title_row);
    assert_eq!(
        app.core_probe().clipboard.kill_ring.last_clipboard_write(),
        Some(title.as_str())
    );
    let tool_top = app.transcript_window().scroll_top;
    let transcript_buf = app.transcript_window().buf;
    assert!(app
        .ui_probe()
        .buf(transcript_buf)
        .expect("expanded transcript buffer")
        .lines()
        .iter()
        .any(|line| line.contains("generated_")));

    app.type_text(&tool_top.saturating_add(450).to_string());
    app.type_char('G');
    app.render_silent();
    let deep_scroll = app.transcript_window().scroll_top;
    assert!(deep_scroll > tool_top + 300);
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    app.render_silent();
    assert!(app.transcript_window().scroll_top > deep_scroll);
}

#[test]
fn committed_view_watcher_dispatches_once_per_revision() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "anchored user".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: (0..40)
            .map(|line| format!("assistant line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    });
    app.render_silent();
    assert!(app.reveal_transcript_record_block(0, 0, false));
    app.render_silent();
    let scroll_top = app.transcript_window().scroll_top;

    assert!(app.run_lua(
        r#"
        _G.committed_view_calls = 0
        _G.committed_view_reg = smelt.transcript.watch_view(function(view)
          assert(smelt.transcript.view().revision == view.revision)
          _G.committed_view_calls = _G.committed_view_calls + 1
          _G.committed_view_revision = view.revision
        end)
        "#
    ));
    app.render_silent();
    assert_eq!(app.lua_int_global("committed_view_calls"), Some(1));
    let revision = app.lua_int_global("committed_view_revision");

    app.render_silent();
    assert_eq!(app.lua_int_global("committed_view_calls"), Some(1));
    assert_eq!(app.lua_int_global("committed_view_revision"), revision);

    assert!(app.run_lua(
        r#"
        _G.second_committed_view_calls = 0
        _G.second_committed_view_reg = smelt.transcript.watch_view(function()
          _G.second_committed_view_calls = _G.second_committed_view_calls + 1
        end)
        "#
    ));
    app.render_silent();
    assert_eq!(app.lua_int_global("committed_view_calls"), Some(1));
    assert_eq!(app.lua_int_global("second_committed_view_calls"), Some(1));

    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "new assistant navigation target".into(),
    });
    app.render_silent();
    assert_eq!(app.transcript_window().scroll_top, scroll_top);
    assert_eq!(app.lua_int_global("committed_view_calls"), Some(2));
    assert_eq!(app.lua_int_global("second_committed_view_calls"), Some(2));
    assert_ne!(app.lua_int_global("committed_view_revision"), revision);
}

#[test]
fn committed_view_watcher_reuses_the_retained_sparse_reader() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 80, 18);
    let opens_before = app
        .conversation_probe()
        .transcript()
        .store_open_attempt_count_for_harness();

    assert!(app.run_lua(
        r#"
        _G.sparse_committed_view_calls = 0
        _G.sparse_committed_view_reg = smelt.transcript.watch_view(function(view)
          local target = assert(view:previous_block({ role = "user" }))
          assert(target.first_line ~= nil)
          _G.sparse_committed_view_calls = _G.sparse_committed_view_calls + 1
        end)
        "#
    ));
    app.render_silent();

    assert_eq!(app.lua_int_global("sparse_committed_view_calls"), Some(1));
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .store_open_attempt_count_for_harness(),
        opens_before,
        "committed-view dispatch and navigation must use the reader retained at resume"
    );
}

#[test]
fn stale_committed_views_and_cross_session_targets_are_rejected() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    app.set_terminal_size(80, 16);
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "first user".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "first response".into(),
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
        text: "second user".into(),
        image_labels: Vec::new(),
        command: false,
        sent_at_ms: None,
    });
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: (0..30)
            .map(|line| format!("second response {line:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    });
    app.render_silent();
    assert!(app.run_lua(
        r#"
        _G.stale_transcript_view = assert(smelt.transcript.view())
        _G.cross_session_target = assert(
          _G.stale_transcript_view:previous_block({ role = "user" })
        )
        assert(not pcall(function()
          _G.stale_transcript_view:previous_block({ role = "unknown" })
        end))
        assert(not pcall(function()
          smelt.transcript.reveal(_G.cross_session_target, { align = "center" })
        end))
        "#
    ));

    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "third assistant response".into(),
    });
    assert!(app.run_lua(
        r#"assert(_G.stale_transcript_view:previous_block({ role = "assistant" }) == nil)"#
    ));

    let session_id = app.session_snapshot().id.clone();
    app.set_session_id_for_harness("different-session".into());
    assert!(app.run_lua("assert(smelt.transcript.reveal(_G.cross_session_target) == false)"));
    app.set_session_id_for_harness(session_id);
}

fn previous_user_record_index(app: &TestApp) -> usize {
    let target = app
        .conversation_probe()
        .transcript()
        .previous_navigation_block(&["user"])
        .expect("previous user target");
    parse_record_index(&target.first_line).unwrap_or_else(|| {
        panic!(
            "previous user target did not include a record marker: {:?}",
            target.first_line
        )
    })
}

pub(super) fn previous_heterogeneous_user_before(index: usize) -> usize {
    index.saturating_sub(1) / 10 * 10
}

fn previous_tail_consecutive_user_before(index: usize, count: usize) -> usize {
    let first_tail_user = count.saturating_sub(2);
    if index > first_tail_user {
        first_tail_user
    } else {
        previous_heterogeneous_user_before(index)
    }
}

pub(super) fn wheel_and_render(app: &mut TestApp, kind: crossterm::event::MouseEventKind) {
    wheel_transcript(app, kind);
    app.render_silent();
}

#[test]
fn resumed_sparse_jump_to_bottom_anchors_previous_user_to_visible_tail() {
    let (mut app, _dir) =
        resumed_transcript_app_from_records(tail_consecutive_user_records(260), 78, 18);

    for _ in 0..8 {
        wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    }
    assert!(
        !app.transcript_window().following_tail,
        "test setup should leave tail-follow mode"
    );

    assert!(
        app.run_lua("smelt.transcript.follow_tail()"),
        "jump-to-bottom lua command should succeed"
    );
    app.render_silent();
    assert!(
        app.transcript_window().following_tail,
        "jump-to-bottom should restore tail-follow"
    );

    let first_visible = first_visible_record_index(&app).expect("visible tail record");
    assert!(
        first_visible < 258,
        "test must keep consecutive tail users below the top visible anchor; first_visible={first_visible}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    let expected = previous_tail_consecutive_user_before(first_visible, 260);
    let target_after_jump = previous_user_record_index(&app);
    assert_eq!(
        target_after_jump,
        expected,
        "jump-to-bottom should anchor previous-user navigation to the visible tail, not the loaded sparse window start; first_visible={first_visible}, lines={:?}",
        transcript_viewport_lines(&app)
    );

    wheel_and_render(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    let first_visible_after_scroll =
        first_visible_record_index(&app).expect("visible record after scroll");
    let expected_after_scroll =
        previous_tail_consecutive_user_before(first_visible_after_scroll, 260);
    assert_eq!(
        previous_user_record_index(&app),
        expected_after_scroll,
        "a small scroll should not be required to repair the previous-user target"
    );
}

#[test]
fn resumed_sparse_tail_scroll_down_keeps_previous_user_target_stable() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(260, 78, 18);
    assert!(
        app.transcript_window().following_tail,
        "resumed transcript test starts pinned to tail"
    );
    let bottom_scroll = app.transcript_window().scroll_top;
    let initial_target = previous_user_record_index(&app);

    for _ in 0..3 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
        app.render_silent();
        assert!(
            app.transcript_window().following_tail,
            "scrolling down at tail should remain tail-following"
        );
        assert_eq!(
            app.transcript_window().scroll_top,
            bottom_scroll,
            "scrolling down at tail should not move the viewport"
        );
        assert_eq!(
            previous_user_record_index(&app),
            initial_target,
            "top pill target changed after wheel-down input at tail"
        );

        app.render_silent();
        assert_eq!(
            previous_user_record_index(&app),
            initial_target,
            "top pill target changed on the idle render after wheel-down at tail"
        );
    }
}

#[test]
fn resumed_sparse_first_wheel_after_tail_jumps_stays_incremental() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(111, 55, 21);

    for _ in 0..12 {
        app.type_char('G');
        app.render_silent();
    }

    app.take_transcript_scroll_trace_frames_for_harness();
    let before = transcript_viewport_lines(&app);
    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    let after = transcript_viewport_lines(&app);
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    assert_eq!(
        &after[3..],
        &before[..before.len() - 3],
        "first wheel-up tick did not move by exactly three visible rows: before={before:?}, after={after:?}, frames={frames:#?}"
    );
}

#[test]
fn resumed_sparse_wheel_bursts_preserve_visible_movement_before_and_after_top() {
    let count = 320;
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(count, 78, 18);
    app.fixed_wheel(3);
    let loaded = app
        .conversation_probe()
        .transcript()
        .history()
        .block_records()
        .len();
    assert!(
        loaded < count / 2,
        "resume test must stay sparse, loaded={loaded}, count={count}"
    );

    for step in 0..70 {
        let before = transcript_viewport_lines(&app);
        for _ in 0..2 {
            wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        }
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        assert_viewport_shifted_up_rows(step, &before, &after, 6);
    }
    assert!(
        !app.transcript_window().following_tail,
        "wheel bursts should leave tail-follow mode"
    );

    let before_down = transcript_viewport_lines(&app);
    for _ in 0..2 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    }
    app.render_silent();
    let after_down = transcript_viewport_lines(&app);
    assert_viewport_shifted_down_rows(0, &before_down, &after_down, 6);

    app.render_silent();
    assert_eq!(
        transcript_viewport_lines(&app),
        after_down,
        "idle render moved the transcript after a direction change"
    );

    for step in 70..400 {
        if app.transcript_window().scroll_top == 0 {
            break;
        }
        let before = transcript_viewport_lines(&app);
        for _ in 0..2 {
            wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        }
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        if before != after {
            assert_viewport_shifted_up_at_most_rows(step, &before, &after, 6);
        }
    }
    assert_eq!(
        app.transcript_window().scroll_top,
        0,
        "wheel bursts did not reach the top of the sparse transcript"
    );
    assert_eq!(
        first_visible_record_index(&app),
        Some(0),
        "the top viewport did not reveal the first sparse transcript record"
    );
    let at_top = transcript_viewport_lines(&app);

    for _ in 0..2 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    }
    app.render_silent();
    let after_top = transcript_viewport_lines(&app);
    assert_viewport_shifted_down_rows(1, &at_top, &after_top, 6);
}

#[test]
fn resumed_sparse_scroll_down_after_scroll_up_does_not_snap_to_tail() {
    let count = 600;
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(count, 78, 18);
    let loaded = app
        .conversation_probe()
        .transcript()
        .history()
        .block_records()
        .len();
    assert!(
        loaded < count / 2,
        "resume test must stay sparse, loaded={loaded}, count={count}"
    );

    assert!(
        app.transcript_window().following_tail,
        "resumed transcript test starts pinned to tail"
    );
    let bottom_scroll = app.transcript_window().scroll_top;

    for _ in 0..140 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
    let after_up = app.transcript_window().scroll_top;
    assert!(
        after_up < bottom_scroll,
        "wheel up should move away from tail: bottom={bottom_scroll}, after_up={after_up}"
    );
    assert!(
        !app.transcript_window().following_tail,
        "wheel up should leave tail-follow mode"
    );

    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollDown);
    app.render_silent();
    let after_down = app.transcript_window().scroll_top;
    assert_eq!(
        after_down,
        after_up.saturating_add(1),
        "first wheel down should move by one wheel tick, not snap to tail; bottom={bottom_scroll}, after_up={after_up}, after_down={after_down}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    assert!(
        after_down < bottom_scroll,
        "first wheel down should remain off tail: bottom={bottom_scroll}, after_down={after_down}"
    );
}

#[test]
fn streaming_tool_and_compaction_updates_do_not_snap_scrolled_transcript_to_tail() {
    let mut app = row_document_transcript_app(180, false);
    app.follow_transcript_tail();
    app.render_silent();
    assert!(app.transcript_window().following_tail);

    for _ in 0..12 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
    }
    let pinned_scroll = app.transcript_window().scroll_top;
    assert!(pinned_scroll > 0, "test must be scrolled away from top");
    assert!(
        !app.transcript_window().following_tail,
        "wheel scroll must pin transcript before streaming updates"
    );

    app.start_tool(
        "stream-write-file".into(),
        "write_file".into(),
        protocol::StyledLines::from_plain("STREAMING_WRITE_FILE should stay hidden"),
        std::collections::HashMap::new(),
    );
    app.render_silent();
    assert_eq!(
        app.transcript_window().scroll_top,
        pinned_scroll,
        "streaming tool start snapped the pinned transcript"
    );
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .all(|line| !line.contains("STREAMING_WRITE_FILE")),
        "streaming tool tail became visible: {:?}",
        transcript_viewport_lines(&app)
    );

    app.push_compaction_preview("STREAMING_COMPACTION should stay hidden");
    app.render_silent();
    assert_eq!(
        app.transcript_window().scroll_top,
        pinned_scroll,
        "streaming compaction preview snapped the pinned transcript"
    );
    assert!(
        !app.transcript_window().following_tail,
        "streaming updates must not re-enable tail-follow"
    );
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .all(|line| !line.contains("STREAMING_COMPACTION")),
        "streaming compaction tail became visible: {:?}",
        transcript_viewport_lines(&app)
    );
}

#[derive(Clone, Copy, Debug)]
enum TranscriptReplayStep {
    WheelUp { ticks: usize },
    WheelDown { ticks: usize },
    CoalescedWheel { rows: isize },
    DragAutoscrollTop { ticks: usize },
    DragAutoscrollBottom { ticks: usize },
    Resize { width: u16, height: u16 },
    StreamingAppend,
    ScrollbarFarSeek { rel_row: u16 },
    WheelUpUntilRecordRangeChanges { max_ticks: usize },
}

#[derive(Default)]
struct TranscriptScrollReplayReport {
    frames: Vec<TranscriptScrollTraceFrame>,
    record_range_changed: bool,
}

struct TranscriptScrollReplay {
    steps: Vec<TranscriptReplayStep>,
}

impl TranscriptScrollReplay {
    fn new(steps: Vec<TranscriptReplayStep>) -> Self {
        Self { steps }
    }

    fn run(self, app: &mut TestApp) -> TranscriptScrollReplayReport {
        app.fixed_wheel(3);
        app.set_transcript_scroll_trace_timings_for_harness(true);
        app.take_transcript_scroll_trace_frames_for_harness();
        let mut report = TranscriptScrollReplayReport::default();
        for step in self.steps {
            match step {
                TranscriptReplayStep::WheelUp { ticks } => {
                    for tick in 0..ticks {
                        let before = app.transcript_window().scroll_top;
                        wheel_transcript(app, crossterm::event::MouseEventKind::ScrollUp);
                        set_replay_trace_input(
                            app,
                            format!("wheel_up:{tick}"),
                            TranscriptScrollIntent::UserDelta { rows: -3 },
                            before,
                        );
                        render_replay_frame(app, &mut report);
                    }
                }
                TranscriptReplayStep::WheelDown { ticks } => {
                    for tick in 0..ticks {
                        let before = app.transcript_window().scroll_top;
                        wheel_transcript(app, crossterm::event::MouseEventKind::ScrollDown);
                        set_replay_trace_input(
                            app,
                            format!("wheel_down:{tick}"),
                            TranscriptScrollIntent::UserDelta { rows: 3 },
                            before,
                        );
                        render_replay_frame(app, &mut report);
                    }
                }
                TranscriptReplayStep::CoalescedWheel { rows } => {
                    let before = app.transcript_window().scroll_top;
                    assert!(app.tui.pan_window(
                        crate::app::TRANSCRIPT_WIN,
                        rows,
                        "coalesced_wheel"
                    ));
                    set_replay_trace_input(
                        app,
                        format!("coalesced_wheel:{rows}"),
                        TranscriptScrollIntent::UserDelta { rows },
                        before,
                    );
                    render_replay_frame(app, &mut report);
                }
                TranscriptReplayStep::DragAutoscrollTop { ticks } => {
                    start_transcript_edge_drag(app, TranscriptDragEdge::Top);
                    for tick in 0..ticks {
                        let before = app.transcript_window().scroll_top;
                        if app.tick_drag_autoscroll_with_transcript_intent() {
                            set_replay_trace_input(
                                app,
                                format!("drag_autoscroll_top:{tick}"),
                                TranscriptScrollIntent::UserDelta { rows: -1 },
                                before,
                            );
                            render_replay_frame(app, &mut report);
                        }
                    }
                    finish_transcript_drag(app);
                }
                TranscriptReplayStep::DragAutoscrollBottom { ticks } => {
                    start_transcript_edge_drag(app, TranscriptDragEdge::Bottom);
                    for tick in 0..ticks {
                        let before = app.transcript_window().scroll_top;
                        if app.tick_drag_autoscroll_with_transcript_intent() {
                            set_replay_trace_input(
                                app,
                                format!("drag_autoscroll_bottom:{tick}"),
                                TranscriptScrollIntent::UserDelta { rows: 1 },
                                before,
                            );
                            render_replay_frame(app, &mut report);
                        }
                    }
                    finish_transcript_drag(app);
                }
                TranscriptReplayStep::Resize { width, height } => {
                    let before = app.transcript_window().scroll_top;
                    let previous_width = app
                        .transcript_window()
                        .viewport
                        .map(|viewport| viewport.content_width)
                        .unwrap_or(width);
                    app.set_terminal_size(width, height);
                    set_replay_trace_input(
                        app,
                        format!("resize:{width}x{height}"),
                        TranscriptScrollIntent::ResizeReflow { previous_width },
                        before,
                    );
                    render_replay_frame(app, &mut report);
                }
                TranscriptReplayStep::StreamingAppend => {
                    let before = app.transcript_window().scroll_top;
                    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                        content: "replay streaming append should not move pinned viewport".into(),
                    });
                    set_replay_trace_input(
                        app,
                        "streaming_append".to_string(),
                        TranscriptScrollIntent::PreserveViewport,
                        before,
                    );
                    render_replay_frame(app, &mut report);
                }
                TranscriptReplayStep::ScrollbarFarSeek { rel_row } => {
                    let before = app.transcript_window().scroll_top;
                    let (row, col, numerator, denominator) =
                        transcript_scrollbar_point(app, rel_row);
                    app.feed_one(SourceEvent::Term(Event::Mouse(
                        crossterm::event::MouseEvent {
                            kind: crossterm::event::MouseEventKind::Down(
                                crossterm::event::MouseButton::Left,
                            ),
                            row,
                            column: col,
                            modifiers: KeyModifiers::empty(),
                        },
                    )));
                    set_replay_trace_input(
                        app,
                        format!("scrollbar_far_seek:{rel_row}"),
                        TranscriptScrollIntent::ScrollbarFraction {
                            numerator,
                            denominator,
                        },
                        before,
                    );
                    render_replay_frame(app, &mut report);
                    app.feed_one(SourceEvent::Term(Event::Mouse(
                        crossterm::event::MouseEvent {
                            kind: crossterm::event::MouseEventKind::Up(
                                crossterm::event::MouseButton::Left,
                            ),
                            row,
                            column: col,
                            modifiers: KeyModifiers::empty(),
                        },
                    )));
                }
                TranscriptReplayStep::WheelUpUntilRecordRangeChanges { max_ticks } => {
                    for tick in 0..max_ticks {
                        if report.record_range_changed {
                            break;
                        }
                        let before = app.transcript_window().scroll_top;
                        wheel_transcript(app, crossterm::event::MouseEventKind::ScrollUp);
                        set_replay_trace_input(
                            app,
                            format!("wheel_up_window_probe:{tick}"),
                            TranscriptScrollIntent::UserDelta { rows: -3 },
                            before,
                        );
                        render_replay_frame(app, &mut report);
                    }
                }
            }
        }
        report
    }
}

#[derive(Clone, Copy)]
enum TranscriptDragEdge {
    Top,
    Bottom,
}

fn render_replay_frame(app: &mut TestApp, report: &mut TranscriptScrollReplayReport) {
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    report.record_range_changed |= frames
        .iter()
        .any(|frame| frame.active_record_range_before != frame.active_record_range_after);
    report.frames.extend(frames);
}

fn set_replay_trace_input(
    app: &mut TestApp,
    input_event_or_tick: String,
    scroll_intent: TranscriptScrollIntent,
    window_scroll_before: crate::smelt_edit::RowIndex,
) {
    let window_scroll_after_input = app.transcript_window().scroll_top;
    app.set_next_transcript_scroll_trace_input(
        crate::app::transcript::scroll_trace::TranscriptScrollTraceRenderInput {
            input_event_or_tick,
            scroll_intent,
            window_scroll_before,
            window_scroll_after_input,
        },
    );
}

fn transcript_content_point(app: &TestApp, rel_row: u16) -> (u16, u16) {
    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    (
        vp.rect
            .y
            .saturating_add(rel_row.min(vp.rect.height.saturating_sub(1))),
        vp.rect.x.saturating_add(vp.gutter_width).saturating_add(1),
    )
}

fn transcript_scrollbar_point(app: &TestApp, rel_row: u16) -> (u16, u16, u64, u64) {
    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let scrollbar = vp.scrollbar.expect("transcript scrollbar");
    let denominator = u64::from(vp.rect.height.saturating_sub(1).max(1));
    let numerator = u64::from(rel_row.min(vp.rect.height.saturating_sub(1)));
    (
        vp.rect
            .y
            .saturating_add(rel_row.min(vp.rect.height.saturating_sub(1))),
        scrollbar.col,
        numerator,
        denominator,
    )
}

fn start_transcript_edge_drag(app: &mut TestApp, edge: TranscriptDragEdge) {
    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let col = vp.rect.x.saturating_add(vp.gutter_width).saturating_add(1);
    let down_row = vp.rect.y.saturating_add(vp.rect.height / 2);
    // Just past the viewport, or on its edge row at the terminal edge.
    let edge_row = match edge {
        TranscriptDragEdge::Top => vp.rect.y.saturating_sub(1),
        TranscriptDragEdge::Bottom => vp.rect.bottom(),
    };
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            row: down_row,
            column: col,
            modifiers: KeyModifiers::empty(),
        },
    )));
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            row: edge_row,
            column: col,
            modifiers: KeyModifiers::empty(),
        },
    )));
}

fn finish_transcript_drag(app: &mut TestApp) {
    let (row, col) = transcript_content_point(app, 1);
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            row,
            column: col,
            modifiers: KeyModifiers::empty(),
        },
    )));
}

#[derive(Clone, Debug)]
struct RevealedUserBlock {
    record_index: usize,
    block_id: u64,
    first_line: String,
}

fn reveal_user_block_via_lua(app: &mut TestApp, direction: &str) -> RevealedUserBlock {
    let view = app
        .conversation_probe()
        .committed_transcript_view()
        .expect("committed transcript view");
    let anchor = view.state.anchor.expect("committed navigation anchor");
    let expected = match direction {
        "previous" => app.conversation_probe().transcript().navigation_block(
            anchor,
            &["user"],
            crate::app::transcript::TranscriptNavigationDirection::Previous,
        ),
        "next" => app.conversation_probe().transcript().navigation_block(
            anchor,
            &["user"],
            crate::app::transcript::TranscriptNavigationDirection::Next,
        ),
        other => panic!("unsupported transcript reveal direction {other}"),
    }
    .expect("semantic user navigation target");
    let snippet = match direction {
        "previous" => {
            r#"
            local view = assert(smelt.transcript.view())
            local block = assert(view:previous_block({ role = "user" }))
            assert(block.role == "user")
            assert(smelt.transcript.reveal(block, { align = "top", move_cursor = true }))
            _G.transcript_revealed_block_id = block.block_id
            _G.transcript_revealed_first_line = block.first_line
            "#
        }
        "next" => {
            r#"
            local view = assert(smelt.transcript.view())
            local block = assert(view:next_block({ role = "user" }))
            assert(block.role == "user")
            assert(smelt.transcript.reveal(block, { align = "top", move_cursor = true }))
            _G.transcript_revealed_block_id = block.block_id
            _G.transcript_revealed_first_line = block.first_line
            "#
        }
        _ => unreachable!(),
    };
    assert!(app.run_lua(snippet));
    let globals = app.lua_probe().lua.globals();
    let block_id = globals
        .get::<u64>("transcript_revealed_block_id")
        .expect("revealed block id");
    let first_line = globals
        .get::<String>("transcript_revealed_first_line")
        .expect("revealed first line");
    assert_eq!(block_id, expected.block_id.get());
    assert_eq!(first_line, expected.first_line);
    RevealedUserBlock {
        record_index: expected.record_index,
        block_id,
        first_line,
    }
}

fn assert_reveal_block_frame(frame: &TranscriptScrollTraceFrame, block: &RevealedUserBlock) {
    assert_eq!(frame.input_event_or_tick, "reveal_block");
    assert!(
        !frame.placeholder_rows_visible,
        "semantic block reveal must not expose sparse placeholders: {frame:?}"
    );
    let first_visible = frame
        .first_visible_content_anchor
        .expect("semantic block reveal must resolve an exact content anchor");
    assert_eq!(
        first_visible.node_id,
        smelt_view::transcript_scene::RenderNodeId::Block(
            smelt_transcript::transcript_model::BlockId::new(block.block_id),
        ),
        "semantic block reveal must align its target block to the viewport top: {frame:?}"
    );
    assert_eq!(
        first_visible.virtual_row, frame.resolved_scroll_top,
        "semantic block reveal must align its target content to the viewport top: {frame:?}"
    );
    match frame.scroll_intent {
        TranscriptScrollIntent::RevealBlock {
            record_index,
            block_id,
            screen_padding_top,
            cursor,
        } => {
            assert_eq!(record_index, block.record_index);
            assert_eq!(
                block_id,
                smelt_transcript::transcript_model::BlockId::new(block.block_id)
            );
            assert_eq!(screen_padding_top, 1, "the scroll pill's top inset");
            assert_eq!(
                cursor,
                Some(crate::app::transcript_scroll::TranscriptRevealCursor::TextStart)
            );
        }
        ref intent => panic!("semantic user navigation collapsed to wrong intent: {intent:?}"),
    }
}

#[test]
fn resumed_sparse_top_scroll_pill_click_advances_without_extra_scroll() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (mut app, _dir) = resumed_heterogeneous_transcript_app(340, 78, 18);
    app.focus_prompt();
    app.render_silent();

    let target_before = previous_user_record_index(&app);
    let cursor_before = app.transcript_window().document_view_state().cursor;
    let top_win = app
        .ui_probe()
        .named_win("smelt.scroll_pills.top.win")
        .expect("visible sparse top scroll pill");
    let label_before =
        top_scroll_pill_label(&app).expect("sparse top scroll pill label before click");
    assert_eq!(parse_record_index(&label_before), Some(target_before));
    let pill_rect = app
        .ui_probe()
        .win(top_win)
        .and_then(|win| win.viewport)
        .expect("sparse top scroll pill viewport")
        .rect;

    app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        row: pill_rect.y,
        column: pill_rect.x.saturating_add(1),
        modifiers: KeyModifiers::empty(),
    })));
    app.render_silent();

    assert_eq!(app.state().app_focus, AppFocus::Prompt);
    assert_eq!(app.ui_probe().focus(), Some(crate::app::PROMPT_WIN));
    assert_eq!(
        app.transcript_window().document_view_state().cursor,
        cursor_before
    );
    let target_after = previous_user_record_index(&app);
    assert!(
        target_after < target_before,
        "top pill should advance after one click without a repairing scroll: before={target_before}, after={target_after}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    let label_after =
        top_scroll_pill_label(&app).expect("sparse top scroll pill label after click");
    assert_ne!(label_after, label_before);
    assert_eq!(parse_record_index(&label_after), Some(target_after));
}

#[test]
fn transcript_previous_and_next_user_reveals_are_full_frame_semantic() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(340, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let cursor_before = app.transcript_window().document_view_state().cursor;
    let previous = reveal_user_block_via_lua(&mut app, "previous");
    assert_eq!(
        app.transcript_window().document_view_state().cursor.row,
        cursor_before.row,
        "pending semantic reveal exposed its cursor before projection"
    );
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("previous user reveal frame");
    assert_reveal_block_frame(frame, &previous);
    let revealed_cursor = app.transcript_window().document_view_state().cursor;
    assert!(
        app.transcript_window()
            .materialized_rows()
            .is_some_and(|rows| rows.contains_abs_row(revealed_cursor.row)),
        "semantic reveal cursor escaped exact backing"
    );
    let lines = transcript_viewport_lines(&app);
    let previous_marker = previous
        .first_line
        .split_whitespace()
        .next()
        .expect("previous user marker");
    assert!(
        revealed_cursor.row > frame.resolved_scroll_top,
        "the cursor stays below the top inset: {frame:?}"
    );
    assert!(
        transcript_cursor_line(&app).contains(previous_marker),
        "the cursor lands on the revealed text: lines={lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains(previous_marker)),
        "previous user target was not revealed in the viewport: target={:?}, lines={lines:?}, frame={frame:?}",
        previous.first_line
    );

    let older = reveal_user_block_via_lua(&mut app, "previous");
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("older previous user reveal frame");
    assert_reveal_block_frame(frame, &older);
    let lines = transcript_viewport_lines(&app);
    let older_marker = older
        .first_line
        .split_whitespace()
        .next()
        .expect("older previous user marker");
    assert!(
        lines.iter().any(|line| line.contains(older_marker)),
        "second previous user target was not revealed in the viewport: target={:?}, lines={lines:?}",
        older.first_line
    );
    assert!(
        older.record_index < previous.record_index,
        "repeated previous-user reveal should walk backward by record identity: previous={previous:?}, older={older:?}"
    );

    app.submit_search(
        crate::app::TRANSCRIPT_WIN,
        SearchDirection::Forward,
        "record-0291".to_string(),
    );
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let next = reveal_user_block_via_lua(&mut app, "next");
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("next user reveal frame");
    assert_reveal_block_frame(frame, &next);
    let lines = transcript_viewport_lines(&app);
    let next_marker = next
        .first_line
        .split_whitespace()
        .next()
        .expect("next user marker");
    assert!(
        lines.iter().any(|line| line.contains(next_marker)),
        "next user target was not revealed in the viewport: target={:?}, lines={lines:?}",
        next.first_line
    );
    assert_eq!(
        next_marker, "record-0300",
        "next user reveal should advance from the sparse search target: next={next:?}"
    );
}

fn semantic_viewport_anchor(
    frame: &TranscriptScrollTraceFrame,
) -> Option<(usize, smelt_transcript::transcript_model::BlockId, RowIndex)> {
    match frame.viewport_anchor_after {
        Some(TranscriptViewportAnchor::Content {
            record_index,
            block_id,
            row_offset,
            ..
        }) => Some((record_index, block_id, row_offset)),
        _ => None,
    }
}

fn assert_monotonic_visible_anchors(frames: &[TranscriptScrollTraceFrame], upward: bool) {
    let mut previous: Option<(usize, smelt_transcript::transcript_model::BlockId, RowIndex)> = None;
    let mut compared = 0;
    for frame in frames {
        let Some(current) = semantic_viewport_anchor(frame) else {
            continue;
        };
        if let Some(previous) = previous {
            let movement = if current.0 != previous.0 {
                Some(current.0.cmp(&previous.0))
            } else if current.1 == previous.1 {
                Some(current.2.cmp(&previous.2))
            } else {
                None
            };
            if let Some(movement) = movement {
                if upward {
                    assert!(
                        !movement.is_gt(),
                        "semantic viewport anchor moved down during upward replay: previous={previous:?}, current={current:?}, frame={frame:?}"
                    );
                } else {
                    assert!(
                        !movement.is_lt(),
                        "semantic viewport anchor moved up during downward replay: previous={previous:?}, current={current:?}, frame={frame:?}"
                    );
                }
                compared += 1;
            }
        }
        previous = Some(current);
    }
    assert!(
        compared > 0,
        "replay did not produce comparable semantic viewport anchors"
    );
}

fn assert_local_scroll_frames_are_exact_and_timed(frames: &[TranscriptScrollTraceFrame]) {
    assert!(!frames.is_empty(), "expected local scroll frames");
    for frame in frames {
        assert!(
            !frame.placeholder_rows_visible,
            "local scroll should not land in sparse placeholders: {frame:?}"
        );
        frame
            .render_or_projection_ms
            .expect("replay should enable projection timings");
        assert!(
            frame.first_visible_content_anchor.is_some(),
            "local scroll should resolve an exact visible content anchor: {frame:?}"
        );
    }
}

fn assert_user_delta_targets_exact_rows(frames: &[TranscriptScrollTraceFrame]) {
    assert!(!frames.is_empty(), "expected user delta frames");
    for frame in frames {
        let TranscriptScrollIntent::UserDelta { .. } = frame.scroll_intent else {
            continue;
        };
        assert!(
            frame.projection_target.exact_target_row().is_some(),
            "user delta should project through an exact local row: {frame:?}"
        );
    }
}

fn assert_user_delta_inputs_do_not_pre_scroll(frames: &[TranscriptScrollTraceFrame]) {
    assert!(!frames.is_empty(), "expected user delta frames");
    assert!(
        frames
            .iter()
            .filter(|frame| matches!(
                frame.scroll_intent,
                TranscriptScrollIntent::UserDelta { .. }
            ))
            .all(|frame| frame.window_scroll_after_input == frame.window_scroll_before),
        "local user delta mutated Window::scroll_top before transcript projection: {frames:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum TranscriptBurstKey {
    CtrlD,
    CtrlU,
    Down,
    Up,
}

impl TranscriptBurstKey {
    fn press(self, app: &mut TestApp) {
        match self {
            Self::CtrlD => app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Self::CtrlU => app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL),
            Self::Down => app.press(KeyCode::Down),
            Self::Up => app.press(KeyCode::Up),
        }
    }

    fn moves_down(self) -> bool {
        matches!(self, Self::CtrlD | Self::Down)
    }

    fn max_rows_per_event(self, viewport_rows: u16) -> RowIndex {
        match self {
            Self::CtrlD | Self::CtrlU => RowIndex::from(viewport_rows.max(1)),
            Self::Down | Self::Up => 1,
        }
    }
}

fn assert_burst_projection_delta_bounded(
    label: &str,
    frames: &[TranscriptScrollTraceFrame],
    before_scroll: RowIndex,
    max_delta: RowIndex,
) {
    let mut checked = 0;
    for frame in frames {
        let TranscriptScrollIntent::UserDelta { .. } = frame.scroll_intent else {
            continue;
        };
        let Some(target) = frame.projection_target.exact_target_row() else {
            panic!("{label} projected user delta through a non-exact target: {frame:?}");
        };
        let delta = target.abs_diff(before_scroll);
        assert!(
            delta <= max_delta,
            "{label} over-accumulated a no-render key burst: before_scroll={before_scroll}, target={target}, delta={delta}, max_delta={max_delta}, frame={frame:?}"
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "{label} produced no user-delta projection frames: {frames:?}"
    );
}

fn run_transcript_key_burst(app: &mut TestApp, label: &str, key: TranscriptBurstKey) {
    const BURST_EVENTS: usize = 80;

    let viewport_rows = app
        .transcript_window()
        .viewport
        .expect("transcript viewport")
        .rect
        .height
        .max(1);
    let before_scroll = app.transcript_window().scroll_top;
    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    for _ in 0..BURST_EVENTS {
        key.press(app);
    }

    let scroll_before_render = app.transcript_window().scroll_top;
    assert_eq!(
        scroll_before_render, before_scroll,
        "{label} mutated Window::scroll_top before projection"
    );

    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_user_delta_targets_exact_rows(&frames);
    assert_user_delta_inputs_do_not_pre_scroll(&frames);
    let max_delta = key
        .max_rows_per_event(viewport_rows)
        .saturating_mul(BURST_EVENTS as RowIndex)
        .saturating_add(RowIndex::from(viewport_rows).saturating_mul(2));
    assert_burst_projection_delta_bounded(label, &frames, before_scroll, max_delta);

    let after_scroll = app.transcript_window().scroll_top;
    if key.moves_down() {
        assert!(
            after_scroll >= before_scroll,
            "{label} moved upward after a downward burst: before_scroll={before_scroll}, after_scroll={after_scroll}, frames={frames:?}"
        );
    } else {
        assert!(
            after_scroll <= before_scroll,
            "{label} moved downward after an upward burst: before_scroll={before_scroll}, after_scroll={after_scroll}, frames={frames:?}"
        );
    }
}

fn prepare_transcript_burst_app(app: &mut TestApp) {
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
}

fn jump_transcript_top(app: &mut TestApp) {
    app.type_char('g');
    app.type_char('g');
    app.render_silent();
    assert_eq!(
        app.transcript_window().scroll_top,
        0,
        "gg should reach the top before a key-repeat burst"
    );
}

fn jump_transcript_bottom(app: &mut TestApp) {
    app.type_char('G');
    settle_transcript_vim_tail(app);
}

fn jump_transcript_middle(app: &mut TestApp) {
    let record = app
        .conversation_probe()
        .transcript()
        .record_total_count()
        .expect("sparse record count")
        / 2;
    assert!(
        app.reveal_transcript_record_block(record, 1, true),
        "middle record reveal failed for record {record}"
    );
    app.render_silent();
    let scroll = app.transcript_window().scroll_top;
    assert!(
        scroll > 0,
        "middle reveal should leave the top: scroll={scroll}"
    );
}

fn assert_user_delta_record_coverage_moves_contiguously(frames: &[TranscriptScrollTraceFrame]) {
    let mut previous: Option<TranscriptRecordTraceRange> = None;
    for frame in frames {
        let TranscriptScrollIntent::UserDelta { .. } = frame.scroll_intent else {
            continue;
        };
        let Some(current) = frame.active_record_range_after else {
            continue;
        };
        if let Some(previous) = previous {
            assert!(
                current.start <= previous.end && previous.start <= current.end,
                "local user delta jumped to disjoint record coverage: previous={previous:?}, current={current:?}, frame={frame:?}"
            );
        }
        previous = Some(current);
    }
}

fn assert_preserve_frames_keep_semantic_anchor(frames: &[TranscriptScrollTraceFrame]) {
    let preserve_frames: Vec<_> = frames
        .iter()
        .filter(|frame| {
            matches!(
                frame.scroll_intent,
                TranscriptScrollIntent::PreserveViewport
                    | TranscriptScrollIntent::ResizeReflow { .. }
            )
        })
        .collect();
    assert!(
        !preserve_frames.is_empty(),
        "replay did not include preserve or resize frames"
    );
    let mut compared = 0;
    for frame in preserve_frames {
        let Some(TranscriptViewportAnchor::Content {
            record_index: before_record,
            block_id: before_block,
            ..
        }) = frame.viewport_anchor_before
        else {
            continue;
        };
        let Some(TranscriptViewportAnchor::Content {
            record_index: after_record,
            block_id: after_block,
            ..
        }) = frame.viewport_anchor_after
        else {
            panic!("preserve frame lost its semantic viewport anchor: {frame:?}");
        };
        assert_eq!(
            (after_record, after_block),
            (before_record, before_block),
            "preserve/resize frame moved to different visible block identity: {frame:?}"
        );
        compared += 1;
        frame
            .render_or_projection_ms
            .expect("replay should enable projection timings");
    }
    assert!(
        compared > 0,
        "replay preserve/resize frames did not expose comparable semantic anchors"
    );
}

#[test]
fn transcript_scroll_replay_covers_velocity_latency_and_sparse_scenarios() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(320, 78, 18);
    let replay = TranscriptScrollReplay::new(vec![
        TranscriptReplayStep::WheelUp { ticks: 8 },
        TranscriptReplayStep::CoalescedWheel { rows: -9 },
        TranscriptReplayStep::WheelDown { ticks: 4 },
        TranscriptReplayStep::DragAutoscrollTop { ticks: 3 },
        TranscriptReplayStep::WheelUpUntilRecordRangeChanges { max_ticks: 80 },
        TranscriptReplayStep::Resize {
            width: 70,
            height: 20,
        },
        TranscriptReplayStep::StreamingAppend,
        TranscriptReplayStep::DragAutoscrollBottom { ticks: 3 },
        TranscriptReplayStep::ScrollbarFarSeek { rel_row: 3 },
    ]);

    let report = replay.run(&mut app);
    assert!(!report.frames.is_empty(), "replay produced no trace frames");
    assert!(
        report.record_range_changed,
        "replay did not cover record-window replacement: {:?}",
        report.frames
    );
    assert!(
        report.frames.iter().any(|frame| matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ResizeReflow { .. }
        )),
        "replay did not cover resize/reflow"
    );
    assert!(
        report.frames.iter().any(|frame| matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ScrollbarFraction { .. }
        )),
        "replay did not cover scrollbar far seek"
    );
    assert!(
        report
            .frames
            .iter()
            .all(|frame| !frame.placeholder_rows_visible),
        "interactive replay exposed sparse transcript placeholders: {:?}",
        report.frames
    );

    let wheel_up_frames: Vec<_> = report
        .frames
        .iter()
        .filter(|frame| {
            frame.input_event_or_tick.starts_with("wheel_up:")
                || frame.input_event_or_tick.starts_with("coalesced_wheel")
        })
        .cloned()
        .collect();
    let wheel_probe_frames: Vec<_> = report
        .frames
        .iter()
        .filter(|frame| {
            frame
                .input_event_or_tick
                .starts_with("wheel_up_window_probe")
        })
        .cloned()
        .collect();
    let drag_top_frames: Vec<_> = report
        .frames
        .iter()
        .filter(|frame| frame.input_event_or_tick.starts_with("drag_autoscroll_top"))
        .cloned()
        .collect();
    let wheel_down_frames: Vec<_> = report
        .frames
        .iter()
        .filter(|frame| frame.input_event_or_tick.starts_with("wheel_down"))
        .cloned()
        .collect();
    let drag_bottom_frames: Vec<_> = report
        .frames
        .iter()
        .filter(|frame| {
            frame
                .input_event_or_tick
                .starts_with("drag_autoscroll_bottom")
        })
        .cloned()
        .collect();
    assert!(
        !wheel_up_frames.is_empty() && !drag_top_frames.is_empty() && !wheel_down_frames.is_empty() && !drag_bottom_frames.is_empty(),
        "replay missing local scroll frame groups: wheel_up={}, probe={}, drag_top={}, wheel_down={}, drag_bottom={}",
        wheel_up_frames.len(),
        wheel_probe_frames.len(),
        drag_top_frames.len(),
        wheel_down_frames.len(),
        drag_bottom_frames.len()
    );
    assert_local_scroll_frames_are_exact_and_timed(&wheel_up_frames);
    if !wheel_probe_frames.is_empty() {
        assert_local_scroll_frames_are_exact_and_timed(&wheel_probe_frames);
    }
    assert_local_scroll_frames_are_exact_and_timed(&drag_top_frames);
    assert_user_delta_record_coverage_moves_contiguously(&drag_top_frames);
    assert_local_scroll_frames_are_exact_and_timed(&wheel_down_frames);
    assert_local_scroll_frames_are_exact_and_timed(&drag_bottom_frames);
    assert_user_delta_record_coverage_moves_contiguously(&drag_bottom_frames);
    assert_user_delta_targets_exact_rows(&wheel_up_frames);
    assert_user_delta_record_coverage_moves_contiguously(&wheel_up_frames);
    if !wheel_probe_frames.is_empty() {
        assert_user_delta_targets_exact_rows(&wheel_probe_frames);
        assert_user_delta_record_coverage_moves_contiguously(&wheel_probe_frames);
    }
    assert_user_delta_targets_exact_rows(&wheel_down_frames);
    assert_user_delta_record_coverage_moves_contiguously(&wheel_down_frames);
    assert_preserve_frames_keep_semantic_anchor(&report.frames);
    assert_monotonic_visible_anchors(&wheel_up_frames, true);
    if !wheel_probe_frames.is_empty() {
        assert_monotonic_visible_anchors(&wheel_probe_frames, true);
    }
    assert_monotonic_visible_anchors(&drag_top_frames, true);
    assert_monotonic_visible_anchors(&wheel_down_frames, false);
    assert_monotonic_visible_anchors(&drag_bottom_frames, false);
}

#[test]
fn transcript_key_repeat_bursts_do_not_overaccumulate_sparse_local_motion() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    prepare_transcript_burst_app(&mut app);

    jump_transcript_top(&mut app);
    run_transcript_key_burst(&mut app, "top Ctrl-D burst", TranscriptBurstKey::CtrlD);
    jump_transcript_top(&mut app);
    run_transcript_key_burst(&mut app, "top Down-arrow burst", TranscriptBurstKey::Down);

    jump_transcript_bottom(&mut app);
    run_transcript_key_burst(&mut app, "bottom Ctrl-U burst", TranscriptBurstKey::CtrlU);
    jump_transcript_bottom(&mut app);
    run_transcript_key_burst(&mut app, "bottom Up-arrow burst", TranscriptBurstKey::Up);

    jump_transcript_middle(&mut app);
    run_transcript_key_burst(&mut app, "middle Ctrl-D burst", TranscriptBurstKey::CtrlD);
    jump_transcript_middle(&mut app);
    run_transcript_key_burst(
        &mut app,
        "middle Down-arrow burst",
        TranscriptBurstKey::Down,
    );
    jump_transcript_middle(&mut app);
    run_transcript_key_burst(&mut app, "middle Ctrl-U burst", TranscriptBurstKey::CtrlU);
    jump_transcript_middle(&mut app);
    run_transcript_key_burst(&mut app, "middle Up-arrow burst", TranscriptBurstKey::Up);
}

#[test]
fn transcript_jump_top_uses_first_record_anchor_from_sparse_tail() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(160, 78, 18);
    prepare_transcript_burst_app(&mut app);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    app.type_char('g');
    app.type_char('g');
    app.render_silent();

    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    assert!(
        frames.iter().any(|frame| matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::RevealBlock {
                record_index: 0,
                screen_padding_top: 0,
                ..
            }
        )),
        "gg should project through the exact first transcript record: {frames:?}"
    );
    assert_eq!(
        first_visible_record_index(&app),
        Some(0),
        "gg did not reveal the first sparse transcript record"
    );
}

#[test]
fn transcript_jump_bottom_projects_sparse_semantic_tail() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(96, 40, 29);

    let mut frames = Vec::new();
    for _ in 0..12 {
        app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::JumpBottom);
        app.render_silent();
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());
    }

    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame.scroll_intent, TranscriptScrollIntent::Tail)),
        "G should project sparse transcript bottom jumps through the semantic tail: {frames:?}"
    );
    assert!(
        frames.iter().all(|frame| !matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ApproximateRowSeek(_)
                | TranscriptScrollIntent::ExactContentAnchor(
                    TranscriptViewportAnchor::EstimatedRow(_)
                )
        )),
        "G used an estimated row instead of the semantic transcript tail: {frames:?}"
    );
}

#[test]
fn transcript_drag_selection_command_does_not_pre_scroll_as_local_delta() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(96, 40, 26);

    app.transcript_scroll_probe_start_edge_drag(TranscriptScrollProbeEdge::Top);
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_command(TranscriptScrollProbeCommand::MoveUp);
    app.transcript_scroll_probe_render();
}

#[test]
fn transcript_append_during_bottom_drag_preserves_sparse_anchor() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(512, 103, 13);

    app.transcript_scroll_probe_start_edge_drag(TranscriptScrollProbeEdge::Bottom);
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_append(193);
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_append(193);
    app.transcript_scroll_probe_render();
}

#[test]
fn transcript_resize_reflow_preserves_sparse_anchor_after_prefix_width_change() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(256, 40, 36);

    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_render();
    app.transcript_scroll_probe_start_edge_drag(TranscriptScrollProbeEdge::Bottom);
    app.transcript_scroll_probe_render();

    app.set_terminal_size(95, 39);
    app.render_silent();

    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames
        .iter()
        .find(|frame| {
            matches!(
                frame.scroll_intent,
                TranscriptScrollIntent::ResizeReflow { .. }
            )
        })
        .expect("resize/reflow trace frame");
    let Some(TranscriptViewportAnchor::Content {
        record_index: before_anchor_record,
        block_id: before_block,
        ..
    }) = frame.viewport_anchor_before
    else {
        panic!("resize should start from a content anchor: {frame:?}");
    };
    let Some(TranscriptViewportAnchor::Content {
        record_index: after_anchor_record,
        block_id: after_block,
        ..
    }) = frame.viewport_anchor_after
    else {
        panic!("resize should preserve a content anchor: {frame:?}");
    };
    assert_eq!(
        (after_anchor_record, after_block),
        (before_anchor_record, before_block),
        "resize/reflow moved to a different sparse transcript block: {frame:?}"
    );
}

#[test]
fn transcript_gg_then_key_repeat_burst_without_intermediate_render_uses_top_base() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    prepare_transcript_burst_app(&mut app);
    jump_transcript_bottom(&mut app);

    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();
    let committed_scroll_before = app.transcript_window().scroll_top;
    app.type_char('g');
    app.type_char('g');
    let extent_reads = app
        .tui
        .conversation
        .transcript()
        .extent_store_read_count_for_harness();
    for _ in 0..80 {
        TranscriptBurstKey::CtrlD.press(&mut app);
    }
    assert_eq!(
        app.transcript_window().scroll_top,
        committed_scroll_before,
        "pending gg and Ctrl-D inputs changed the exact committed viewport before rendering"
    );

    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let window_switches = frames
        .iter()
        .filter(|frame| frame.active_record_range_before != frame.active_record_range_after)
        .count();
    assert!(
        app.tui
            .conversation
            .transcript().extent_store_read_count_for_harness()
            <= extent_reads + 3 * window_switches,
        "queued local motion after gg read the extent index beyond one prefix pair and one record batch per window"
    );
    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_user_delta_targets_exact_rows(&frames);
    assert_user_delta_inputs_do_not_pre_scroll(&frames);
    let viewport_rows = app
        .transcript_window()
        .viewport
        .expect("transcript viewport")
        .rect
        .height
        .max(1);
    let max_delta = RowIndex::from(viewport_rows)
        .saturating_mul(80)
        .saturating_add(RowIndex::from(viewport_rows).saturating_mul(2));
    assert_burst_projection_delta_bounded("gg then Ctrl-D burst", &frames, 0, max_delta);
}

#[test]
fn transcript_drag_autoscroll_top_crosses_sparse_windows_without_teleport() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let initial_record = first_visible_record_index(&app).expect("initial visible record");
    start_transcript_edge_drag(&mut app, TranscriptDragEdge::Top);
    let mut frames = Vec::new();
    for tick in 0..900 {
        let before = transcript_viewport_lines(&app);
        if app.tick_drag_autoscroll_with_transcript_intent() {
            app.render_silent();
            let after = transcript_viewport_lines(&app);
            assert_viewport_shifted_up_rows(tick, &before, &after, 1);
            frames.extend(app.take_transcript_scroll_trace_frames_for_harness());
        }
    }
    finish_transcript_drag(&mut app);

    let final_record = first_visible_record_index(&app).expect("final visible record");
    assert!(
        final_record.saturating_add(100) < initial_record,
        "drag autoscroll did not move through older sparse content: initial_record={initial_record}, final_record={final_record}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_monotonic_visible_anchors(&frames, true);
}

#[test]
fn transcript_drag_autoscroll_bottom_crosses_sparse_windows_without_locking() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    assert!(app.reveal_transcript_record_block(120, 1, true));
    app.render_silent();
    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let initial_record = first_visible_record_index(&app).expect("initial visible record");
    assert!(
        initial_record < 200,
        "test must start high in sparse content, got record {initial_record}: {:?}",
        transcript_viewport_lines(&app)
    );
    start_transcript_edge_drag(&mut app, TranscriptDragEdge::Bottom);
    let mut frames = Vec::new();
    let mut latest = initial_record;
    for tick in 0..320 {
        let before = transcript_viewport_lines(&app);
        assert!(
            app.tick_drag_autoscroll_with_transcript_intent(),
            "bottom-edge drag tick {tick} stopped before reaching newer content: first={:?}, last={:?}, scroll_top={}, lines={:?}",
            first_visible_record_index(&app),
            last_visible_record_index(&app),
            app.transcript_window().scroll_top,
            transcript_viewport_lines(&app)
        );
        app.render_silent();
        let after = transcript_viewport_lines(&app);
        assert_viewport_shifted_down_rows(tick, &before, &after, 1);
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());
        let current = first_visible_record_index(&app).unwrap_or_else(|| {
            panic!(
                "bottom-edge drag tick {tick} rendered no visible record marker: lines={:?}",
                transcript_viewport_lines(&app)
            )
        });
        assert!(
            current >= latest,
            "bottom-edge drag moved backward: latest={latest}, current={current}, lines={:?}",
            transcript_viewport_lines(&app)
        );
        latest = current;
    }
    finish_transcript_drag(&mut app);

    let final_record = first_visible_record_index(&app).expect("final visible record");
    assert!(
        final_record > initial_record.saturating_add(40),
        "bottom-edge drag autoscroll did not advance through newer sparse content: initial_record={initial_record}, final_record={final_record}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    assert!(
        frames.len() >= 300,
        "bottom-edge drag produced too few frames before locking: {} frames",
        frames.len()
    );
    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_monotonic_visible_anchors(&frames, false);
    assert_user_delta_targets_exact_rows(&frames);
    assert_user_delta_inputs_do_not_pre_scroll(&frames);
    assert_user_delta_record_coverage_moves_contiguously(&frames);
}

#[test]
fn transcript_drag_autoscroll_bottom_stops_at_real_bottom() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    prepare_transcript_burst_app(&mut app);
    jump_transcript_bottom(&mut app);
    let viewport_rows = app
        .transcript_window()
        .viewport
        .expect("transcript viewport")
        .rect
        .height
        .max(1);
    let state = app.transcript_window().document_view_state();
    let max_scroll = state
        .materialized
        .total_rows
        .saturating_sub(RowIndex::from(viewport_rows));
    assert!(
        app.transcript_window().scroll_top >= max_scroll,
        "G should reach the real transcript bottom before testing drag boundary: scroll={}, max_scroll={max_scroll}, state={state:?}",
        app.transcript_window().scroll_top,
    );

    start_transcript_edge_drag(&mut app, TranscriptDragEdge::Bottom);
    assert!(
        !app.tick_drag_autoscroll_with_transcript_intent(),
        "bottom-edge drag autoscroll should stop when the resolved viewport is already at the real bottom"
    );
    finish_transcript_drag(&mut app);
}

#[test]
fn transcript_drag_autoscroll_bottom_no_input_renders_do_not_undo_ticks() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    assert!(app.reveal_transcript_record_block(120, 1, true));
    app.render_silent();
    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    start_transcript_edge_drag(&mut app, TranscriptDragEdge::Bottom);
    let mut frames = Vec::new();
    for tick in 0..80 {
        let before_scroll = app.transcript_window().scroll_top;
        assert!(
            app.tick_drag_autoscroll_with_transcript_intent(),
            "bottom-edge drag tick {tick} stopped before a real boundary"
        );
        app.render_silent();
        let after_tick_scroll = app.transcript_window().scroll_top;
        let after_tick_lines = transcript_viewport_lines(&app);
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());

        app.render_silent();
        let after_idle_scroll = app.transcript_window().scroll_top;
        let after_idle_lines = transcript_viewport_lines(&app);
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());
        assert_eq!(
            after_idle_scroll, after_tick_scroll,
            "no-input render after bottom-edge drag tick {tick} changed the resolved scroll row: before_scroll={before_scroll}, after_tick_scroll={after_tick_scroll}, after_idle_scroll={after_idle_scroll}, frames={frames:?}"
        );
        assert_eq!(
            after_idle_lines, after_tick_lines,
            "no-input render after bottom-edge drag tick {tick} changed visible content: before_scroll={before_scroll}, after_tick_scroll={after_tick_scroll}, after_idle_scroll={after_idle_scroll}, frames={frames:?}"
        );
    }
    finish_transcript_drag(&mut app);

    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_user_delta_inputs_do_not_pre_scroll(&frames);
}

#[test]
fn transcript_cursor_down_inside_viewport_moves_one_row_without_scrolling() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    assert!(app.reveal_transcript_record_block(120, 1, true));
    app.render_silent();
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);

    let viewport_rows = app
        .transcript_window()
        .viewport
        .map(|viewport| viewport.rect.height)
        .expect("transcript viewport");
    let (click_row, click_col) = transcript_content_point(&app, 2);
    let mouse = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        row: click_row,
        column: click_col,
        modifiers: KeyModifiers::empty(),
    };
    let pos = app
        .document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, mouse)
        .expect("transcript cursor position");
    let mut state = app.transcript_window().document_view_state();
    state.cursor = pos;
    state.selection_anchor = None;
    app.set_transcript_document_view(state);
    app.render_silent();

    for step in 0..4 {
        let before_lines = transcript_viewport_lines(&app);
        let before = app.transcript_window().document_view_state();
        let before_scroll = app.transcript_window().scroll_top;
        let now = app.core_probe().clock.instant_now();
        app.execute_document_view_command_for_win(
            crate::app::TRANSCRIPT_WIN,
            crate::smelt_edit::DocumentCommand::MoveRows(1),
            viewport_rows,
            now,
        );
        app.render_silent();
        let after_lines = transcript_viewport_lines(&app);
        let after = app.transcript_window().document_view_state();
        let after_scroll = app.transcript_window().scroll_top;
        assert_eq!(
            after_scroll, before_scroll,
            "cursor-down step {step} scrolled before the cursor reached the edge: before_lines={before_lines:?}, after_lines={after_lines:?}"
        );
        assert_eq!(
            after.cursor.row,
            before.cursor.row.saturating_add(1),
            "cursor-down step {step} did not move exactly one row inside the viewport: before={:?}, after={:?}, lines={after_lines:?}",
            before.cursor,
            after.cursor
        );
        assert_eq!(
            after_lines, before_lines,
            "cursor-down step {step} changed visible content before the cursor reached the edge"
        );
    }
}

#[test]
fn transcript_cursor_down_at_lower_edge_moves_one_visible_row_per_step() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    assert!(app.reveal_transcript_record_block(120, 1, true));
    app.render_silent();
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);

    let viewport_rows = app
        .transcript_window()
        .viewport
        .map(|viewport| viewport.rect.height)
        .expect("transcript viewport");
    let lower_edge = viewport_rows.saturating_sub(1);
    let (click_row, click_col) = transcript_content_point(&app, lower_edge);
    let mouse = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        row: click_row,
        column: click_col,
        modifiers: KeyModifiers::empty(),
    };
    let pos = app
        .document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, mouse)
        .expect("transcript cursor position");
    let mut state = app.transcript_window().document_view_state();
    state.cursor = pos;
    state.selection_anchor = None;
    app.set_transcript_document_view(state);
    app.render_silent();
    app.set_transcript_scroll_trace_timings_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let mut frames = Vec::new();
    for step in 0..160 {
        let before_lines = transcript_viewport_lines(&app);
        let before = app.transcript_window().document_view_state();
        let before_scroll = app.transcript_window().scroll_top;
        let before_screen_row = before.cursor.row.saturating_sub(before_scroll);
        assert_eq!(
            before_screen_row, lower_edge as u64,
            "cursor must stay parked at the lower edge before step {step}: cursor={:?}, scroll_top={before_scroll}, lines={before_lines:?}",
            before.cursor
        );

        let now = app.core_probe().clock.instant_now();
        app.execute_document_view_command_for_win(
            crate::app::TRANSCRIPT_WIN,
            crate::smelt_edit::DocumentCommand::MoveRows(1),
            viewport_rows,
            now,
        );
        app.render_silent();
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());

        let after_lines = transcript_viewport_lines(&app);
        let after = app.transcript_window().document_view_state();
        let after_scroll = app.transcript_window().scroll_top;
        let after_screen_row = after.cursor.row.saturating_sub(after_scroll);
        assert_eq!(
            after_screen_row, before_screen_row,
            "cursor-down step {step} moved the cursor away from the lower edge: before_cursor={:?}, after_cursor={:?}, before_scroll={before_scroll}, after_scroll={after_scroll}, after_lines={after_lines:?}",
            before.cursor, after.cursor
        );
        assert!(
            after.cursor.row >= after_scroll
                && after.cursor.row < after_scroll.saturating_add(u64::from(viewport_rows)),
            "cursor-down step {step} left the cursor outside the resolved viewport: after_cursor={:?}, after_scroll={after_scroll}, after_lines={after_lines:?}",
            after.cursor
        );
        assert_viewport_shifted_down_one_row(step, &before_lines, &after_lines);
    }

    assert_local_scroll_frames_are_exact_and_timed(&frames);
    assert_user_delta_inputs_do_not_pre_scroll(&frames);
    assert!(
        frames.iter().all(|frame| !matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ExactContentAnchor(TranscriptViewportAnchor::EstimatedRow(_))
        )),
        "cursor-down lower-edge movement fell back to estimated exact-row anchors: {frames:?}"
    );
    assert_user_delta_record_coverage_moves_contiguously(&frames);
}

#[test]
fn transcript_cursor_down_scroll_crosses_sparse_windows_without_locking() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(900, 78, 18);
    app.configure_transcript_vim(true, crate::smelt_edit::VimMode::Normal);
    app.set_transcript_scroll_trace_for_harness(true);
    for _ in 0..180 {
        wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
        app.render_silent();
        app.take_transcript_scroll_trace_frames_for_harness();
    }
    let start = first_visible_record_index(&app).expect("initial visible record");
    let start_row = app.transcript_window().scroll_top;
    let (click_row, click_col) = transcript_content_point(&app, 1);
    let mouse = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        row: click_row,
        column: click_col,
        modifiers: KeyModifiers::empty(),
    };
    let pos = app
        .document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, mouse)
        .expect("transcript cursor position");
    let mut state = app.transcript_window().document_view_state();
    state.cursor = pos;
    state.selection_anchor = None;
    app.set_transcript_document_view(state);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();
    let mut latest = start;
    let mut frames = Vec::new();

    for step in 0..220 {
        let viewport_rows = app
            .transcript_window()
            .viewport
            .map(|viewport| viewport.rect.height)
            .expect("transcript viewport");
        let now = app.core_probe().clock.instant_now();
        app.execute_document_view_command_for_win(
            crate::app::TRANSCRIPT_WIN,
            crate::smelt_edit::DocumentCommand::MoveRows(1),
            viewport_rows,
            now,
        );
        app.render_silent();
        frames.extend(app.take_transcript_scroll_trace_frames_for_harness());
        let current = first_visible_record_index(&app).unwrap_or_else(|| {
            panic!(
                "cursor-down step {step} rendered no visible record marker: lines={:?}",
                transcript_viewport_lines(&app)
            )
        });
        assert!(
            current >= latest,
            "cursor-down scroll moved backward: latest={latest}, current={current}, lines={:?}",
            transcript_viewport_lines(&app)
        );
        latest = current;
    }

    let final_scroll = app.transcript_window().scroll_top;
    let final_cursor = app.transcript_window().document_view_state().cursor;
    assert!(
        final_scroll > start_row.saturating_add(40),
        "cursor-down scrolling locked before advancing the viewport: start_row={start_row}, final_scroll={final_scroll}, final_cursor={final_cursor:?}, lines={:?}",
        transcript_viewport_lines(&app)
    );
    assert!(
        frames.iter().any(|frame| matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::UserDelta { rows } if rows > 0
        )),
        "cursor-down document scrolling did not produce semantic UserDelta frames: {frames:?}"
    );
    assert!(
        frames.iter().all(|frame| !matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ExactContentAnchor(TranscriptViewportAnchor::EstimatedRow(_))
        )),
        "cursor-down document scrolling fell back to estimated exact-row anchors: {frames:?}"
    );
    assert_monotonic_visible_anchors(&frames, false);
    assert_user_delta_record_coverage_moves_contiguously(&frames);
}

#[test]
fn transcript_scrollbar_click_preserves_fraction_intent() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(160, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    let (row, column, _, _) = transcript_scrollbar_point(&app, 3);
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            row,
            column,
            modifiers: KeyModifiers::empty(),
        },
    )));
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("scrollbar render frame");

    assert!(
        matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::ScrollbarFraction { .. }
        ),
        "scrollbar clicks must preserve a fraction intent instead of collapsing to {:?}",
        frame.scroll_intent
    );
}

#[test]
fn resumed_transcript_scrollbar_drag_moves_thumb_with_pointer() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(400, 120, 32);
    let window = app.transcript_window();
    let viewport = window.viewport.expect("transcript viewport");
    let bar = viewport.scrollbar.expect("transcript scrollbar");
    assert_painted_scrollbar_drag_follows_pointer(&mut app, viewport.rect, bar, window.scroll_top);
}

/// Drag a tail-pinned scrollbar thumb to the top one row at a time and assert
/// the painted thumb stays under the pointer on every frame, including frames
/// where background window loads refine the row estimates.
pub(super) fn assert_painted_scrollbar_drag_follows_pointer(
    app: &mut TestApp,
    rect: crate::smelt_edit::Rect,
    bar: crate::smelt_edit::ScrollbarState,
    scroll_top: RowIndex,
) {
    let start = bar.display_metrics(scroll_top);
    assert_eq!(start.thumb_top, start.max_thumb_top, "drag starts at tail");
    assert!(
        start.max_thumb_top >= 8,
        "fixture needs room to drag: {start:?}"
    );
    let track = rect.y..rect.y + bar.viewport_rows;
    let mouse = |kind, row| {
        SourceEvent::Term(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            row,
            column: bar.col,
            modifiers: KeyModifiers::empty(),
        }))
    };
    let painted = |app: &mut TestApp| {
        app.settle_lua();
        app.render_silent();
        app.painted_scrollbar_thumb_top(bar.col, track.clone())
            .expect("painted thumb")
    };

    let grab_row = rect.y + start.thumb_top;
    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        grab_row,
    ));
    let mut observed = vec![painted(app)];
    for step in 1..=start.max_thumb_top {
        app.feed_one(mouse(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            grab_row - step,
        ));
        observed.push(painted(app));
        app.feed_one(SourceEvent::Tick(16));
        app.tick_timers();
        observed.push(painted(app));
    }
    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
        rect.y,
    ));
    observed.push(painted(app));

    let expected: Vec<u16> = std::iter::once(start.thumb_top)
        .chain((1..=start.max_thumb_top).flat_map(|step| {
            let top = start.thumb_top - step;
            [top, top]
        }))
        .chain(std::iter::once(0))
        .collect();
    assert_eq!(
        observed, expected,
        "painted thumb must follow the pointer one row per drag step"
    );
}

#[test]
fn resumed_transcript_scrollbar_drag_is_continuous_through_exact_boundaries() {
    let mut app = TestApp::builder().build();
    app.install_sparse_transcript_scroll_fixture(900, 100, 40);
    app.set_terminal_size(100, 100);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let viewport = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    assert_eq!(viewport.rect.height, 95, "regression fixture viewport");
    let scrollbar = viewport.scrollbar.expect("transcript scrollbar");
    let initial_metrics = scrollbar.metrics(app.transcript_window().scroll_top);
    let start_rel_row = initial_metrics.thumb_top;
    let mouse = |kind, rel_row: u16| {
        SourceEvent::Term(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            row: viewport.rect.y.saturating_add(rel_row),
            column: scrollbar.col,
            modifiers: KeyModifiers::empty(),
        }))
    };

    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        start_rel_row,
    ));
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let mut previous_pointer = None;
    let mut previous_thumb = None;
    for pointer_row in [73, 72, 71, 70, 69] {
        app.feed_one(mouse(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            pointer_row,
        ));
        app.render_silent();

        let frames = app.take_transcript_scroll_trace_frames_for_harness();
        let frame = frames.last().expect("scrollbar drag frame");
        let window = app.transcript_window();
        let current_viewport = window.viewport.expect("current transcript viewport");
        let current_scrollbar = current_viewport.scrollbar.expect("current scrollbar");
        let thumb_top = current_scrollbar.metrics(window.scroll_top).thumb_top;

        assert!(
            matches!(
                frame.scroll_intent,
                TranscriptScrollIntent::ScrollbarFraction { .. }
            ),
            "scrollbar drag collapsed to a numeric row: {frame:?}"
        );
        assert!(
            matches!(
                frame.projection_target,
                crate::app::transcript::scroll_trace::TranscriptProjectionTargetTrace::StableRowDelta {
                    delta: 0,
                    ..
                }
            ),
            "scrollbar drag did not resolve through an exact semantic anchor: {frame:?}"
        );
        assert!(
            thumb_top.abs_diff(pointer_row) <= 1,
            "painted thumb left the pointer at exact-tape boundary: pointer={pointer_row}, thumb={thumb_top}, frame={frame:?}"
        );
        if let (Some(previous_pointer), Some(previous_thumb)) = (previous_pointer, previous_thumb) {
            assert_eq!(previous_pointer - pointer_row, 1);
            assert!(
                thumb_top <= previous_thumb && previous_thumb.abs_diff(thumb_top) <= 1,
                "one-cell drag caused a discontinuous thumb jump: previous={previous_thumb}, current={thumb_top}, frame={frame:?}"
            );
        }
        assert!(
            !frame.placeholder_rows_visible,
            "committed scrollbar content must be exact: {frame:?}"
        );
        assert!(
            frame.first_visible_content_anchor.is_some()
                && frame.last_visible_content_anchor.is_some(),
            "committed scrollbar viewport lacks exact semantic anchors: {frame:?}"
        );
        assert!(
            transcript_viewport_lines(&app)
                .iter()
                .any(|line| line.contains("record-")),
            "committed scrollbar viewport exposed no semantic transcript content: {frame:?}"
        );
        let materialized_rows = frame
            .materialized_range
            .end
            .saturating_sub(frame.materialized_range.start);
        assert!(
            materialized_rows <= u64::from(viewport.rect.height).saturating_mul(3),
            "scrollbar seek materialized an unbounded row range: {frame:?}"
        );
        let active = frame
            .active_record_range_after
            .expect("semantic seek active record range");
        // Every record takes at least a row, and a window about a fresh
        // window's rows.
        let max_records =
            crate::app::transcript::TranscriptDocument::record_window_rows(viewport.rect.height)
                * 5
                / 4;
        assert!(
            (active.end.saturating_sub(active.start) as u64) <= max_records,
            "scrollbar seek activated an unbounded source window: {frame:?}"
        );

        previous_pointer = Some(pointer_row);
        previous_thumb = Some(thumb_top);
    }

    let scroll_before_release = app.transcript_window().scroll_top;
    let thumb_before_release = previous_thumb.expect("dragged thumb");
    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
        69,
    ));
    app.render_silent();
    let window = app.transcript_window();
    let release_scrollbar = window
        .viewport
        .and_then(|viewport| viewport.scrollbar)
        .expect("release scrollbar");
    assert_eq!(
        window.scroll_top, scroll_before_release,
        "release snapped viewport"
    );
    assert_eq!(
        release_scrollbar.metrics(window.scroll_top).thumb_top,
        thumb_before_release,
        "release snapped scrollbar thumb"
    );
}

#[test]
fn scrollbar_drag_retains_exact_viewport_while_far_seek_loads() {
    let mut app = TestApp::builder().build();
    app.install_sparse_transcript_scroll_fixture(5000, 100, 40);
    app.set_terminal_size(100, 100);
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let viewport = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    let scrollbar = viewport.scrollbar.expect("transcript scrollbar");
    let start_rel_row = scrollbar
        .metrics(app.transcript_window().scroll_top)
        .thumb_top;
    let mouse = |kind, rel_row: u16| {
        SourceEvent::Term(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            row: viewport.rect.y.saturating_add(rel_row),
            column: scrollbar.col,
            modifiers: KeyModifiers::empty(),
        }))
    };
    let assert_exact_coverage = |app: &TestApp| {
        let window = app.transcript_window();
        let materialized = window
            .materialized_rows()
            .expect("transcript materialized rows");
        assert!(
            materialized.covers_viewport(window.scroll_top, viewport.rect.height),
            "visible transcript range {:?} escaped exact backing {:?}",
            materialized.viewport_range(window.scroll_top, viewport.rect.height),
            materialized.materialized_range(),
        );
    };

    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        start_rel_row,
    ));
    app.render_silent();
    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
        50,
    ));
    app.render_silent();
    app.take_transcript_scroll_trace_frames_for_harness();

    let committed_scroll_top = app.transcript_window().scroll_top;
    let committed_lines = transcript_viewport_lines(&app);
    assert!(
        committed_lines.iter().any(|line| line.contains("record-")),
        "settled first seek must display exact transcript content"
    );
    assert_exact_coverage(&app);

    // The first records lie outside the window the seek above loaded.
    for pointer_row in [8, 7, 6] {
        app.feed_one(mouse(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            pointer_row,
        ));
        let frame = app.render_unsettled_silent();
        let transcript_rows =
            &frame.rows[usize::from(viewport.rect.y)..usize::from(viewport.rect.bottom())];
        assert!(
            transcript_rows.iter().any(|line| line.contains("record-")),
            "pending far seek painted an empty transcript frame: {transcript_rows:?}"
        );

        assert!(
            app.tui.conversation.transcript().window_load_is_pending(),
            "regression fixture must keep the far seek asynchronous"
        );
        let pending_window = app.transcript_window();
        let pending_scrollbar = pending_window
            .viewport
            .and_then(|viewport| viewport.scrollbar)
            .expect("pending transcript scrollbar");
        let pending_thumb = pending_scrollbar
            .display_metrics(pending_window.scroll_top)
            .thumb_top;
        assert!(
            pending_thumb.abs_diff(pointer_row) <= 1,
            "pending scrollbar thumb left the pointer: pointer={pointer_row}, thumb={pending_thumb}"
        );
        assert_eq!(
            app.transcript_window().scroll_top,
            committed_scroll_top,
            "pending far seek changed the committed viewport"
        );
        assert_eq!(
            transcript_viewport_lines(&app),
            committed_lines,
            "pending far seek exposed rows outside the committed exact viewport"
        );
        assert_exact_coverage(&app);
    }

    app.feed_one(mouse(
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
        6,
    ));
    let released_frame = app.render_unsettled_silent();
    let released_rows =
        &released_frame.rows[usize::from(viewport.rect.y)..usize::from(viewport.rect.bottom())];
    assert!(
        released_rows.iter().any(|line| line.contains("record-")),
        "releasing a pending seek exposed an empty transcript frame: {released_rows:?}"
    );
    assert_eq!(app.transcript_window().scroll_top, committed_scroll_top);
    assert_exact_coverage(&app);

    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    assert!(
        frames.iter().all(|frame| !frame.placeholder_rows_visible),
        "settled scrollbar seek exposed sparse placeholders: {frames:?}"
    );
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("record-")),
        "settled far seek must display exact transcript content"
    );
    let settled_window = app.transcript_window();
    let settled_thumb = settled_window
        .viewport
        .and_then(|viewport| viewport.scrollbar)
        .expect("settled transcript scrollbar")
        .display_metrics(settled_window.scroll_top)
        .thumb_top;
    assert!(
        settled_thumb.abs_diff(6) <= 1,
        "a stale window load replaced the latest drag target: thumb={settled_thumb}"
    );
    assert_exact_coverage(&app);
}

#[test]
fn transcript_scroll_search_jump_preserves_semantic_scroll_intent() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(160, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    app.submit_search(
        crate::app::TRANSCRIPT_WIN,
        SearchDirection::Forward,
        "record-0150".to_string(),
    );
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("search jump render frame");

    assert!(
        matches!(
            frame.scroll_intent,
            TranscriptScrollIntent::SearchJump {
                anchor: crate::app::transcript::TranscriptSearchAnchor::Content(_),
                ..
            }
        ),
        "search jumps must preserve a semantic content anchor instead of collapsing to {:?}",
        frame.scroll_intent
    );
    assert!(
        !frame.placeholder_rows_visible,
        "search reveal must not expose sparse placeholders: {frame:?}"
    );
    assert!(
        frame.first_visible_content_anchor.is_some(),
        "search reveal must resolve exact visible content: {frame:?}"
    );
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("record-0150")),
        "search reveal did not place the matched record in the viewport: {:?}",
        transcript_viewport_lines(&app)
    );
}

#[test]
fn transcript_search_jump_keeps_cursor_on_heterogeneous_match_start_after_render() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(180, 78, 18);

    app.submit_search(
        crate::app::TRANSCRIPT_WIN,
        SearchDirection::Forward,
        "assistant paragraph".to_string(),
    );
    app.render_silent();

    let range = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("heterogeneous search match");
    let cursor = app
        .transcript_window()
        .row_cursor()
        .expect("transcript cursor");
    let cursor_row = app
        .transcript_rows_and_breaks_range(cursor.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert_eq!(
        cursor,
        range.start,
        "cursor_row={cursor_row:?}, viewport={:?}",
        transcript_viewport_lines(&app)
    );
    assert_eq!(
        smelt_buffer::text::slice(&cursor_row, cursor.byte_col..range.end.byte_col),
        "assistant paragraph"
    );
}

#[test]
fn transcript_wheel_preserves_user_delta_intent() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(160, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    wheel_transcript(&mut app, crossterm::event::MouseEventKind::ScrollUp);
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("wheel render frame");

    assert_eq!(
        frame.scroll_intent,
        TranscriptScrollIntent::UserDelta { rows: -1 },
        "wheel replay must preserve the semantic user delta instead of collapsing to {:?}",
        frame.scroll_intent
    );
    assert_eq!(
        frame.window_scroll_after_input, frame.window_scroll_before,
        "transcript wheel input must not mutate Window::scroll_top before projection: {frame:?}"
    );
}

#[test]
fn transcript_drag_autoscroll_preserves_user_delta_intent() {
    let (mut app, _dir) = resumed_heterogeneous_transcript_app(160, 78, 18);
    app.set_transcript_scroll_trace_for_harness(true);
    app.take_transcript_scroll_trace_frames_for_harness();

    start_transcript_edge_drag(&mut app, TranscriptDragEdge::Top);
    assert!(
        app.tick_drag_autoscroll_with_transcript_intent(),
        "transcript edge drag should request a semantic scroll tick"
    );
    app.render_silent();
    let frames = app.take_transcript_scroll_trace_frames_for_harness();
    let frame = frames.first().expect("drag autoscroll render frame");
    let state = app.transcript_window().document_view_state();

    assert_eq!(
        frame.scroll_intent,
        TranscriptScrollIntent::UserDelta { rows: -1 },
        "drag autoscroll must preserve the semantic user delta instead of collapsing to {:?}",
        frame.scroll_intent
    );
    assert_eq!(
        frame.window_scroll_after_input, frame.window_scroll_before,
        "transcript drag autoscroll must not mutate Window::scroll_top before projection: {frame:?}"
    );
    assert_eq!(
        state.cursor.row, frame.resolved_scroll_top,
        "top-edge drag selection end should follow the pointer to the projected leading row"
    );
}

#[test]
fn resumed_grouped_tail_keeps_warm_projection_viewport_bounded() {
    let viewport_rows = 24;
    let (mut app, _dir) =
        resumed_transcript_app_from_records(consecutive_tool_records(900), 80, viewport_rows);

    app.tui
        .conversation
        .transcript_mut()
        .reset_projection_counters_for_harness();
    let frame = app.render_to_frame().text();

    assert!(frame.contains("explore"), "frame: {frame}");
    let counters = app
        .conversation_probe()
        .transcript()
        .projection_counters_for_harness();
    assert_eq!(
        counters.full_layout_materializations, 0,
        "a warm grouped viewport must not materialize the exact loaded transcript layout"
    );
    assert!(
        counters.max_range_materialized_rows <= usize::from(viewport_rows) * 2,
        "warm projection materialized {} rows for a {viewport_rows}-row viewport",
        counters.max_range_materialized_rows
    );
}

pub(super) fn resumed_heterogeneous_transcript_app(
    count: usize,
    width: u16,
    height: u16,
) -> (TestApp, tempfile::TempDir) {
    resumed_transcript_app_from_records(heterogeneous_resume_records(count), width, height)
}

pub(super) fn resumed_transcript_app_from_records(
    records: Vec<smelt_core::TranscriptBlockRecord>,
    width: u16,
    height: u16,
) -> (TestApp, tempfile::TempDir) {
    static NEXT_SESSION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    let dir = tempfile::tempdir().expect("sessions root");
    let serial = NEXT_SESSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let session_id = format!("e{serial:063x}");
    let mut session = smelt_session::Session::new(1, dir.path().to_path_buf());
    session.id = session_id.clone();
    let store = crate::session_fixtures::save_session_fixture(dir.path(), &session, &records);
    let loaded = crate::app::transcript::LoadedTranscript::stored_tail(store, width, height)
        .expect("tail transcript");
    let mut app = TestApp::builder().build();
    app.set_terminal_size(width, height);
    app.replace_transcript_document_for_harness(
        crate::app::transcript::TranscriptDocument::from_loaded_transcript(loaded),
    );
    app.focus_transcript();
    app.follow_transcript_tail();
    app.render_silent();
    (app, dir)
}

pub(super) fn heterogeneous_resume_records(count: usize) -> Vec<smelt_core::TranscriptBlockRecord> {
    use smelt_transcript::transcript_model::Block;

    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for idx in 0..count {
        let marker = format!("record-{idx:04}");
        match idx % 10 {
            0 => source.push(Block::User {
                text: format!(
                    "{marker} user prompt with image labels and wrapped text {}",
                    "u ".repeat(12)
                ),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            }),
            1 => source.push(Block::Text {
                content: format!(
                    "{marker} assistant paragraph\n\n```diff\n- old {idx}\n+ new {idx}\n```\n{}",
                    "markdown wrap ".repeat(20)
                )
                .into(),
            }),
            2 => source.push(Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                kind: protocol::ReasoningKind::Raw,
                content: format!("{marker} thinking trace {}", "reasoning ".repeat(28)).into(),
            }),
            3 => source.push(Block::CodeLine {
                content: format!("{marker} let value_{idx} = compute({idx});"),
                lang: "rust".into(),
            }),
            4 => source.push(Block::Exec {
                command: format!("echo {marker}"),
                output: format!("{marker} stdout line\n{}", "exec output ".repeat(18)).into(),
            }),
            5 => source.push(Block::Compacted {
                summary: format!("{marker} compacted summary {}", "summary ".repeat(10)),
                kept: Vec::new(),
            }),
            6 => source.push(Block::CompactionPreview {
                summary: format!("{marker} streaming preview {}", "preview ".repeat(15)),
            }),
            7 => source.push(Block::ToolCall {
                call_id: format!("read-file-{idx}"),
                name: "read_file".into(),
                summary: protocol::StyledLines::from_plain(format!(
                    "{marker} read_file src/{idx}.rs"
                )),
                args: std::collections::HashMap::from([(
                    "file_path".to_string(),
                    serde_json::json!(format!("src/{idx}.rs")),
                )])
                .into(),
            }),
            8 => source.push(Block::ToolCall {
                call_id: format!("grep-{idx}"),
                name: "grep".into(),
                summary: protocol::StyledLines::from_plain(format!("{marker} grep needle")),
                args: std::collections::HashMap::from([(
                    "pattern".to_string(),
                    serde_json::json!(marker),
                )])
                .into(),
            }),
            _ => source.push(Block::Delivery {
                text: format!("{marker} background process finished"),
                event: protocol::DeliveryEvent::Notice,
                body: None,
            }),
        };
    }
    source.history.block_records()
}

fn consecutive_tool_records(count: usize) -> Vec<smelt_core::TranscriptBlockRecord> {
    use smelt_transcript::transcript_model::Block;

    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for idx in 0..count {
        source.push(Block::ToolCall {
            call_id: format!("read-file-{idx}"),
            name: "read_file".into(),
            summary: protocol::StyledLines::from_plain(format!("read_file src/{idx}.rs")),
            args: std::collections::HashMap::from([(
                "file_path".to_string(),
                serde_json::json!(format!("src/{idx}.rs")),
            )])
            .into(),
        });
    }
    source.history.block_records()
}

fn tail_consecutive_user_records(count: usize) -> Vec<smelt_core::TranscriptBlockRecord> {
    use smelt_transcript::transcript_model::Block;

    let mut source = smelt_transcript::content::transcript::Transcript::new();
    for idx in 0..count {
        let marker = format!("record-{idx:04}");
        if idx % 10 == 0 || idx >= count.saturating_sub(2) {
            source.push(Block::User {
                text: format!("{marker} user prompt {}", "u ".repeat(8)),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            });
        } else {
            source.push(Block::Text {
                content: format!("{marker} assistant output\n{}", "tail context ".repeat(18))
                    .into(),
            });
        }
    }
    source.history.block_records()
}

pub(super) fn wheel_transcript(app: &mut TestApp, kind: crossterm::event::MouseEventKind) {
    let vp = app
        .transcript_window()
        .viewport
        .expect("transcript viewport");
    app.feed_one(SourceEvent::Term(Event::Mouse(
        crossterm::event::MouseEvent {
            kind,
            row: vp.rect.y.saturating_add(1),
            column: vp.rect.x.saturating_add(vp.gutter_width).saturating_add(1),
            modifiers: KeyModifiers::empty(),
        },
    )));
}

fn assert_viewport_shifted_up_rows(step: usize, before: &[String], after: &[String], rows: usize) {
    assert_eq!(
        before.len(),
        after.len(),
        "wheel-up step {step} changed viewport line count: before={before:?}, after={after:?}"
    );
    let overlap = before.len().saturating_sub(rows);
    assert!(
        overlap > 0,
        "wheel-up step {step} needs more viewport rows than movement: before={before:?}"
    );
    assert_eq!(
        &after[rows..rows + overlap],
        &before[..overlap],
        "wheel-up step {step} did not shift by exactly {rows} visible rows"
    );
}

fn assert_viewport_shifted_down_rows(
    step: usize,
    before: &[String],
    after: &[String],
    rows: usize,
) {
    assert_eq!(
        before.len(),
        after.len(),
        "wheel-down step {step} changed viewport line count: before={before:?}, after={after:?}"
    );
    let overlap = before.len().saturating_sub(rows);
    assert!(
        overlap > 0,
        "wheel-down step {step} needs more viewport rows than movement: before={before:?}"
    );
    assert!(
        after[..overlap] == before[rows..rows + overlap],
        "wheel-down step {step} did not shift by exactly {rows} visible rows: before={before:?}, after={after:?}, expected_overlap={:?}, actual_overlap={:?}",
        &before[rows..rows + overlap],
        &after[..overlap],
    );
}

fn assert_viewport_shifted_up_at_most_rows(
    step: usize,
    before: &[String],
    after: &[String],
    max_rows: usize,
) {
    assert_eq!(
        before.len(),
        after.len(),
        "wheel-up step {step} changed viewport line count: before={before:?}, after={after:?}"
    );
    let actual_rows = (1..=max_rows).find(|&rows| {
        let overlap = before.len().saturating_sub(rows);
        overlap > 0 && after[rows..rows + overlap] == before[..overlap]
    });
    assert!(
        actual_rows.is_some(),
        "wheel-up step {step} did not shift upward by 1..={max_rows} visible rows: before={before:?}, after={after:?}"
    );
}

fn assert_viewport_shifted_down_at_most_rows(
    step: usize,
    before: &[String],
    after: &[String],
    max_rows: usize,
) {
    assert_eq!(
        before.len(),
        after.len(),
        "wheel-down step {step} changed viewport line count: before={before:?}, after={after:?}"
    );
    let actual_rows = (1..=max_rows).find(|&rows| {
        let overlap = before.len().saturating_sub(rows);
        overlap > 0 && after[..overlap] == before[rows..rows + overlap]
    });
    assert!(
        actual_rows.is_some(),
        "wheel-down step {step} did not shift downward by 1..={max_rows} visible rows: before={before:?}, after={after:?}"
    );
}

fn assert_viewport_shifted_down_one_row(step: usize, before: &[String], after: &[String]) {
    assert_eq!(
        before.len(),
        after.len(),
        "cursor-down step {step} changed viewport line count: before={before:?}, after={after:?}"
    );
    let overlap = before.len().saturating_sub(1);
    assert!(
        overlap > 0,
        "cursor-down step {step} needs a non-empty viewport: before={before:?}, after={after:?}"
    );
    assert_eq!(
        &after[..overlap],
        &before[1..],
        "cursor-down step {step} did not shift the viewport by exactly one visible row"
    );
}

pub(super) fn first_visible_record_index(app: &TestApp) -> Option<usize> {
    transcript_viewport_lines(app)
        .into_iter()
        .find_map(|line| parse_record_index(&line))
}

fn last_visible_record_index(app: &TestApp) -> Option<usize> {
    transcript_viewport_lines(app)
        .into_iter()
        .filter_map(|line| parse_record_index(&line))
        .next_back()
}

pub(super) fn parse_record_index(line: &str) -> Option<usize> {
    let start = line.find("record-")? + "record-".len();
    let digits: String = line[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[test]
fn transcript_tail_follow_keeps_cursor_fixed_relative_to_viewport() {
    let mut app = row_document_transcript_app(100, true);

    app.type_char('G');
    app.render_silent();

    let win = app.transcript_window();
    let viewport_rows = win
        .viewport
        .map(|v| v.rect.height)
        .expect("transcript viewport after render");
    let total_rows = transcript_total_rows(&app);
    assert_eq!(transcript_row_cursor_row(&app), total_rows - 1);

    // Put the transcript cursor on a visible row above the bottom, then
    // re-enable sticky-bottom scrolling. New transcript rows should move
    // the cursor to the row now under the same screen cell.
    for _ in 0..3 {
        app.type_char('k');
    }
    app.render_silent();
    let screen_row_before = app
        .transcript_window()
        .cursor_screen_row(viewport_rows)
        .expect("cursor should be visible before append");
    let cursor_before = transcript_row_cursor_row(&app);
    assert!(cursor_before < total_rows - 1);
    assert!(!app.transcript_window().following_tail);

    app.follow_transcript_tail();
    app.render_silent();
    assert!(app.transcript_window().following_tail);
    assert_eq!(
        app.transcript_window().cursor_screen_row(viewport_rows),
        Some(screen_row_before)
    );

    for i in 0..10 {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("new row {i:03} alpha beta").into(),
        });
    }
    app.render_silent();

    let win = app.transcript_window();
    assert!(
        transcript_total_rows(&app) > total_rows,
        "content was appended"
    );
    assert!(
        win.is_following_tail(),
        "should still be following tail after append"
    );
    assert_eq!(
        win.cursor_screen_row(viewport_rows),
        Some(screen_row_before),
        "cursor should stay fixed relative to the viewport"
    );
}

#[test]
fn transcript_jump_to_bottom_preserves_cursor_screen_row() {
    let mut app = row_document_transcript_app(100, true);
    let win = app.transcript_window();
    let viewport_rows = win
        .viewport
        .map(|v| v.rect.height)
        .expect("transcript viewport after render");

    // Scroll up so the viewport is no longer at the tail. Wheel-style panning
    // keeps the cursor on the same screen row.
    app.pan_transcript_by_lines(-(viewport_rows as isize * 3), viewport_rows);

    app.render_silent();
    let win = app.transcript_window();
    assert!(
        !win.is_following_tail(),
        "scrolled up should break tail-follow"
    );
    let screen_row_before = win
        .cursor_screen_row(viewport_rows)
        .expect("cursor should be visible");

    // Jump to bottom via the same API the bottom pill uses.
    app.jump_transcript_to_bottom();
    app.render_silent();

    let win = app.transcript_window();
    assert!(win.is_following_tail(), "jump_to_bottom should engage tail");
    assert_eq!(
        win.cursor_screen_row(viewport_rows),
        Some(screen_row_before),
        "cursor should stay on the same screen row after jumping to bottom"
    );
}

#[test]
fn record_window_keeps_large_blocks_within_its_byte_budget() {
    const BUDGET: usize = 2 << 20;
    const BLOCKS: usize = 200;
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(100, 32);
    app.tui.conversation.transcript_mut().set_memory_budget(
        crate::app::transcript::TranscriptMemoryBudget {
            record_window: BUDGET,
            rendered_rows: 4 << 20,
        },
    );
    let body = "large block payload ".repeat(64 * 1024 / 20);
    for index in 0..BLOCKS {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("large block {index}\n\n{body}").into(),
        });
        if index % 50 == 49 {
            app.save_session_and_flush();
        }
    }
    app.save_session_and_flush();
    app.render_silent();

    // The window may pass its budget by the tail's slack and keeps the record
    // above it.
    let bound = BUDGET + BUDGET / 8 + 2 * (body.len() + 1024);
    let assert_within_budget = |app: &TestApp, context: &str| {
        let memory = app.conversation_probe().transcript().memory_snapshot();
        assert!(
            memory.resident_bytes <= bound && memory.window_records < BLOCKS,
            "{context}: {memory:?}"
        );
    };
    assert_within_budget(&app, "tail");

    app.focus_transcript();
    app.type_char('g');
    app.type_char('g');
    app.render_silent();
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("large block 0")),
        "gg did not show the first block"
    );
    assert_within_budget(&app, "top");

    app.type_char('G');
    app.render_silent();
    assert!(
        transcript_viewport_lines(&app)
            .iter()
            .any(|line| line.contains("large block payload")),
        "G did not show the last block"
    );
    assert_within_budget(&app, "bottom");
}
