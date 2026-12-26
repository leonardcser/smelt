use super::*;

impl TuiApp {
    pub(crate) fn has_transcript_content(&mut self) -> bool {
        !self.transcript.is_empty()
    }

    /// Explicit loaded transcript materialization for APIs/tests that request the
    /// currently loaded post-render display text. Do not use for normal viewport
    /// rendering.
    pub(crate) fn materialize_loaded_transcript_display_rows(&mut self) -> Arc<Vec<String>> {
        let _perf = smelt_perf::perf::begin("transcript:materialize_rows_loaded:explicit");
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width, true);
        let theme = self.ui.theme().clone();
        let rows = self.transcript.build_rows(&self.lua, width, &theme);
        self.restore_transcript_view_anchors(width, anchors);
        rows
    }

    /// Marks the content of the view, to find it again once rows change. A
    /// view at the tail holds the tail with `keep_tail`, else its cursor.
    pub(in crate::app) fn capture_transcript_view_anchors(
        &mut self,
        width: u16,
        keep_tail: bool,
    ) -> TranscriptViewAnchors {
        let win = self.transcript_win();
        let scroll_top = win.scroll_top();
        let marks = win.document_view_state().marks();
        let at_tail = self
            .window_scroll_snapshot(crate::app::TRANSCRIPT_WIN)
            .is_some_and(|scroll| scroll.follow || scroll.is_pinned_to_tail(win));
        let search_current = self
            .overlays
            .search_session()
            .filter(|session| session.target == crate::app::TRANSCRIPT_WIN)
            .and_then(|session| session.transcript_match());
        let transcript = &mut self.transcript;
        let hold = if keep_tail && at_tail {
            TranscriptViewHold::Tail
        } else if let Some(screen_row) = marks.cursor.row.checked_sub(scroll_top) {
            TranscriptViewHold::Cursor { screen_row }
        } else {
            TranscriptViewHold::Top(transcript.mark_position(
                &self.lua,
                width,
                smelt_edit::DocPosition {
                    row: scroll_top,
                    byte_col: 0,
                },
            ))
        };
        TranscriptViewAnchors {
            hold,
            marks: transcript.mark_view(&self.lua, width, marks),
            search_current,
        }
    }

    pub(in crate::app) fn restore_transcript_view_anchors(
        &mut self,
        width: u16,
        anchors: TranscriptViewAnchors,
    ) {
        let theme = self.ui.theme().clone();
        let transcript = &mut self.transcript;
        let marks = transcript.position_of_view_marks(&self.lua, width, anchors.marks);
        let scroll_top = match anchors.hold {
            TranscriptViewHold::Tail => None,
            TranscriptViewHold::Cursor { screen_row } => {
                Some(marks.cursor.row.saturating_sub(screen_row))
            }
            TranscriptViewHold::Top(mark) => {
                Some(transcript.position_of_mark(&self.lua, width, mark).row)
            }
        };
        let search_current = anchors.search_current.and_then(|current| {
            transcript.current_search_match(&self.lua, width, &theme, &current)
        });

        if let Some(win) = self.ui.win_mut(crate::app::TRANSCRIPT_WIN) {
            let mut state = win.document_view_state();
            state.set_marks(marks);
            win.set_document_view_state(state);
            match scroll_top {
                Some(row) => win.pin_scroll(row),
                None => win.follow_tail(),
            }
        }

        if let Some(matched) = search_current {
            self.overlays.set_transcript_search_match(matched);
        }
    }

    /// Has the next projection show the cursor's content at `screen_row`. The
    /// view follows the tail when it ends there.
    pub(super) fn project_held_transcript_cursor(
        &mut self,
        width: u16,
        screen_row: smelt_edit::RowIndex,
        scroll_before: smelt_edit::RowIndex,
    ) {
        let cursor = self.transcript_win().document_view_state().cursor;
        let anchor = self
            .transcript
            .viewport_anchor_at_row(&self.lua, width, cursor.row);
        self.record_transcript_scroll_intent_for_projection(
            "fold",
            TranscriptScrollIntent::RevealPosition {
                anchor,
                target_screen_row: screen_row,
                cursor_byte_col: Some(cursor.byte_col),
                follow_at_tail: true,
            },
            scroll_before,
            TranscriptProjectionRestore::default(),
            Some(cursor.row.saturating_sub(screen_row)),
        );
    }
}
